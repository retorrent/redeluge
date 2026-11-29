// SPDX-License-Identifier: GPL-3.0-or-later
//! The methods the daemon exposes.
//!
//! Authorisation levels are not written here: they come from
//! `contract/rpc-api.json`, extracted from the Python daemon. A method whose
//! level drifted would otherwise be invisible until someone with a read-only
//! account deleted a torrent.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use redeluge_contract::{Contract, Transport};
use redeluge_libtorrent::{flags, AddTorrent, FlagChange};
use redeluge_rencode::Value;
use tokio::sync::Mutex;

use crate::auth::{AuthLevel, AuthManager};
use crate::config::Config;
use crate::events::Event;
use crate::maketorrent;
use crate::manager::{restore_request, Manager};
use crate::prefs;
use crate::rpc::{CallContext, Rpc, RpcError};
use crate::state::TorrentState;
use crate::torrent::{Torrent, TorrentOptions};

/// The daemon's version, as reported to clients.
///
/// This fork's own, taken from the crate so a release cannot forget to change
/// it. It used to answer Deluge's `2.2.1`, and the cost of not doing that any
/// more is worth writing down rather than discovering: a client that checks
/// the version to decide whether it can speak to this daemon — Radarr, Sonarr,
/// the GTK client, any thin client — sees a number it does not recognise and
/// can refuse to connect. The API it is checking about has not changed; only
/// the name on it has.
pub const REPORTED_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The one plugin this daemon answers for, by the name Deluge gave it.
pub const EMULATED_PLUGIN: &str = "Label";

/// The methods that exist because of it.
///
/// Deluge's plugins register their own RPC methods, so a daemon with the Label
/// plugin enabled advertises these on top of the core's own. They are not in
/// `contract/rpc-api.json` because that was extracted from the core, and they
/// are listed here rather than derived so that adding one is a deliberate act
/// with a test to match.
///
/// Why they exist at all: every program built on Deluge's API asks
/// `core.get_enabled_plugins` whether Label is there and then calls these.
/// Radarr and Sonarr will not let you set a download category without it, and
/// say "Label plugin not activated" instead.
pub const PLUGIN_METHODS: &[&str] = &[
    "core.disable_plugin",
    "core.enable_plugin",
    "core.get_available_plugins",
    "core.get_enabled_plugins",
    "label.add",
    "label.get_config",
    "label.get_labels",
    "label.get_options",
    "label.remove",
    "label.set_config",
    "label.set_options",
    "label.set_torrent",
];

/// The methods that are this daemon's own.
///
/// Not Deluge's, and deliberately not in the `core.` namespace so that nobody
/// has to wonder which is which: a client that finds `redeluge.*` in the
/// method list knows exactly what it has found, and no future Deluge method
/// can collide with one of these. They are advertised for the same reason the
/// Label plugin's are — a list that does not say what can be called misleads.
pub const REDELUGE_METHODS: &[&str] = &[
    "redeluge.ban_torrents",
    "redeluge.create_torrent",
    "redeluge.delete_orphans",
    "redeluge.get_arr",
    "redeluge.get_banned",
    "redeluge.get_create_torrent",
    "redeluge.get_created_torrent",
    "redeluge.get_identity_clients",
    "redeluge.get_orphans",
    "redeluge.get_recent_actions",
    "redeluge.get_storage",
    "redeluge.get_archive_info",
    "redeluge.get_torrent_archive",
    "redeluge.get_peers",
    "redeluge.get_tracker_health",
    "redeluge.get_tracker_info",
    "redeluge.list_directory",
    "redeluge.send_banned",
    "redeluge.set_arr",
    "redeluge.test_arr",
    "redeluge.test_feed",
    "redeluge.unban_torrents",
    "redeluge.update_ui",
];

/// The ones of those that a read-only account has no business calling.
///
/// The rest report on torrents that account can already see, which is reading.
/// These two are not that. Building a torrent hashes a directory, writes a file
/// and can add a torrent to the session; listing a directory hands back the
/// daemon's filesystem, which is nothing to do with any torrent. Both take the
/// level Deluge gives the nearest thing it has — `core.create_torrent` and
/// `core.get_completion_paths` are both `Normal` — rather than a level chosen
/// here.
const REDELUGE_PRIVILEGED_METHODS: &[&str] = &[
    // Banning deletes the files of what it bans, and the other two act on
    // an *arr instance on this daemon's behalf.
    "redeluge.ban_torrents",
    "redeluge.send_banned",
    "redeluge.unban_torrents",
    "redeluge.get_arr",
    "redeluge.create_torrent",
    "redeluge.get_orphans",
    "redeluge.list_directory",
    // Reading a feed is the daemon fetching an address the caller chose, which
    // is not a read of anything this daemon holds: a read-only account could
    // otherwise use it to ask the daemon what answers on the network it sits
    // in. It is set beside the rules it tests, and those need this level too.
    "redeluge.test_feed",
];

/// Everything a call can reach.
pub struct Core {
    pub manager: Manager,
    pub config: Mutex<Config>,
    pub auth: Mutex<AuthManager>,
    pub config_dir: PathBuf,
    /// Set when `daemon.shutdown` is called, so the main loop can stop.
    pub shutdown: tokio::sync::Notify,
    /// The torrents being built, and the finished ones not yet collected.
    pub creations: crate::maketorrent::Jobs,
    /// This core, for the work that outlives the call that started it.
    ///
    /// Building a torrent runs on its own task and may then add what it built,
    /// which needs everything an ordinary add needs: the configuration, the
    /// session, the copy of the file kept for a restart. A weak handle rather
    /// than a strong one so that a job in flight cannot keep a shut-down daemon
    /// alive; a job that outlives the core simply stops before the add.
    me: std::sync::Weak<Self>,
}

impl Core {
    pub fn new(
        manager: Manager,
        config: Config,
        auth: AuthManager,
        config_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            manager,
            config: Mutex::new(config),
            auth: Mutex::new(auth),
            config_dir,
            shutdown: tokio::sync::Notify::new(),
            creations: crate::maketorrent::Jobs::default(),
            me: me.clone(),
        })
    }

    /// Restores the torrents a previous run left behind.
    pub async fn restore(&self) -> usize {
        let config_dir = self.config_dir.clone();

        // Archive targets that are down now. A torrent on one is restored
        // paused and not checked against the disk: checking finds no files,
        // throws its progress away, and once resumed it downloads everything
        // again into the empty mount point.
        let targets = crate::features::archive::Settings::from_config(
            self.config.lock().await.get("archive"),
        )
        .usable();
        let mut offline = Vec::new();
        for target in targets {
            if !crate::features::archive::probe(target.path.clone()).await {
                tracing::warn!(target = %target.name, path = %target.path,
                    "archive target is offline at startup; its torrents stay paused");
                offline.push(target.path);
            }
        }

        let restored = self
            .manager
            .with(move |state| {
                let saved = crate::manager::SessionState::load_state(&config_dir);
                let state_dir = state.state_dir();
                let mut count = 0;
                state.archive_offline = offline;

                for mut options in saved {
                    let on_offline = options
                        .save_path
                        .as_deref()
                        .is_some_and(|path| state.on_offline_archive(path));
                    if on_offline && !options.paused {
                        options.archive_paused = true;
                        options.archive_was_managed = options.auto_managed;
                        options.paused = true;
                        options.auto_managed = false;
                    }
                    let Some(mut request) = restore_request(&options, &state_dir) else {
                        tracing::warn!(id = %options.torrent_id,
                            "no torrent file or magnet, skipping");
                        continue;
                    };
                    // Resume data is what makes this a restore rather than a
                    // fresh add: without it every torrent rechecks from disk.
                    if let Some(blob) = state.load_resume_data(&options.torrent_id) {
                        request.resume_data = blob;
                    }
                    if on_offline {
                        request.flags = request
                            .flags
                            .set_to(redeluge_libtorrent::flags::NO_VERIFY_FILES, true);
                    }

                    match state.session.add_torrent(&request) {
                        Ok(id) => {
                            state.torrents.insert(id.clone(), Torrent::new(id, options));
                            count += 1;
                        }
                        Err(err) => tracing::error!(id = %options.torrent_id,
                            error = %err, "could not restore a torrent"),
                    }
                }
                count
            })
            .await
            .unwrap_or(0);

        if restored > 0 {
            tracing::info!(restored, "restored torrents from the previous run");
        }
        restored
    }

    /// Writes the configuration, so a fresh install has a file to edit.
    ///
    /// Loading fills in every missing key, which on a first run is all of them.
    /// Without this the file never appears and an operator has nothing to
    /// change, which is how the first run of this daemon shipped with no
    /// core.conf at all.
    pub async fn save_config(&self) {
        let mut config = self.config.lock().await;
        if let Err(err) = config.save() {
            tracing::error!(error = %err, "could not write the configuration");
        }
    }

    /// Loads the country database, if there is one to load.
    ///
    /// Two places it can come from, in this order. A path someone set in
    /// `geoip_db_location`, which is Deluge's own key and means "I have
    /// provided this file myself". Failing that, the copy the downloader keeps,
    /// when that is turned on. Without either the peer country is simply
    /// empty, which is what it has always been.
    ///
    /// The stock value of `geoip_db_location` is skipped rather than tried:
    /// Deluge pointed it at a system path holding a format retired in 2019, so
    /// a value nobody has changed is not a file anybody has.
    pub async fn load_country_database(&self) {
        const RETIRED_DEFAULT: &str = "/usr/share/GeoIP/GeoIP.dat";

        let (mut path, config_dir) = {
            let config = self.config.lock().await;
            let path = config
                .string("geoip_db_location")
                .unwrap_or_default()
                .to_owned();
            (path, self.config_dir.clone())
        };
        if path == RETIRED_DEFAULT {
            path.clear();
        }
        if path.is_empty() {
            let cached = crate::features::countrydb::Settings::cache_path(&config_dir);
            if cached.is_file() {
                path = cached.display().to_string();
            }
        }
        if path.is_empty() {
            return;
        }
        let lookup = crate::geoip::CountryLookup::open(std::path::Path::new(&path));
        let _ = self
            .manager
            .with(move |state| state.set_country_lookup(lookup))
            .await;
    }

    /// Pushes the whole configuration into libtorrent.
    pub async fn apply_config(&self) {
        let settings = {
            let config = self.config.lock().await;
            let mut settings = prefs::to_settings(&config);
            // Appended rather than folded in: in `rotate` this draws a client,
            // so it is a different answer every time it is called, and the
            // torrent add path calls it again on its own.
            settings.extend(prefs::identity_settings(&config));
            // The schedule's reduced limits go over the configured ones, here
            // rather than only when the hour changes: anything that reapplies
            // the configuration (saving a preference) would otherwise lift
            // them until the next change of state.
            let schedule =
                crate::features::scheduler::Settings::from_config(config.get("scheduler"));
            let (weekday, hour) = crate::features::local_weekday_and_hour();
            if schedule.state_at(weekday, hour) == crate::features::scheduler::State::Slow {
                settings.extend(crate::features::slow_limits(&schedule));
            }
            settings
        };
        let count = settings.len();

        let outcome = self
            .manager
            .with(move |state| state.session.apply_settings(&settings))
            .await;

        match outcome {
            Ok(Ok(())) => tracing::info!(count, "applied session settings"),
            Ok(Err(err)) => tracing::error!(error = %err, "could not apply session settings"),
            Err(err) => tracing::error!(error = %err, "the torrent manager is not answering"),
        }
    }

    /// Pauses or resumes every torrent, and remembers which it is.
    ///
    /// The session flag is what makes a paused session report every torrent as
    /// paused rather than as whatever it was; the schedule uses this for its
    /// stopped hours, and so does `core.pause_session`.
    pub async fn set_session_paused(&self, paused: bool) -> Result<(), String> {
        self.manager
            .with(move |state| {
                state.session_paused = paused;

                if paused {
                    // Only what is running, and remember which those were. A
                    // torrent that was already paused is not this pause's to
                    // undo later.
                    state.paused_by_session.clear();
                    for status in state.session.all_torrent_status() {
                        if status.is_paused {
                            continue;
                        }
                        let change = FlagChange::new().set_to(flags::PAUSED, true);
                        if state.session.set_flags(&status.info_hash, change).is_ok() {
                            state.paused_by_session.insert(status.info_hash);
                        }
                    }
                    return;
                }

                // Resuming starts what this pause stopped, and nothing else.
                // Resuming everything undid every deliberate pause in the
                // session, and the scheduler performs a resume at startup, so
                // no pause of any kind survived a restart.
                for id in std::mem::take(&mut state.paused_by_session) {
                    let change = FlagChange::new().set_to(flags::PAUSED, false);
                    let _ = state.session.set_flags(&id, change);
                }
            })
            .await
            .map_err(|err| err.to_string())?;

        self.manager.announce(if paused {
            Event::SessionPaused
        } else {
            Event::SessionResumed
        });
        Ok(())
    }

    /// How long the idle rule waits before pausing, for the countdown.
    ///
    /// Read from the same settings the rule acts on, and bounded the same way,
    /// so what the interface counts down to is when it will actually happen.
    async fn idle_grace(&self) -> u64 {
        let config = self.config.lock().await;
        crate::features::idlepause::Settings::from_config(config.get("idle_pause"))
            .sane()
            .grace
    }

    /// The per-tracker rules, out of `core.conf`.
    ///
    /// Read for the status as well as for the sweep, because the status
    /// reports when each rule is due and has to be reading the same numbers
    /// the sweep acts on.
    async fn tracker_rules(&self) -> crate::features::tracker::Settings {
        let config = self.config.lock().await;
        crate::features::tracker::Settings::from_config(config.get("tracker")).sane()
    }

    // ------------------------------------------------------------- labels

    /// The register of labels, out of `core.conf`.
    async fn labels(&self) -> crate::features::label::Settings {
        let config = self.config.lock().await;
        crate::features::label::Settings::from_config(config.get("label"))
    }

    /// Writes the register back.
    async fn store_labels(
        &self,
        labels: &crate::features::label::Settings,
    ) -> Result<(), RpcError> {
        let mut config = self.config.lock().await;
        config
            .set("label", labels.to_json())
            .map_err(|err| RpcError::new("InvalidConfigError", err.to_string()))?;
        let _ = config.save();
        Ok(())
    }

    /// Puts a torrent in a label, creating the label if it is new.
    ///
    /// Creating it is a deliberate divergence from the plugin, which raised on
    /// an unknown label. Every program that drives this adds the label and
    /// then sets it, and the add is the call most likely to have been skipped,
    /// retried out of order, or lost against a daemon that restarted. Refusing
    /// here means a torrent silently lands with no category; creating it means
    /// the label exists, which is what was asked for either way.
    pub async fn assign_label(&self, torrent_id: &str, label: &str) -> Result<(), RpcError> {
        let label = normalise_label(label);

        let mut labels = self.labels().await;
        let options = if label.is_empty() {
            None
        } else {
            if labels.add(&label) {
                self.store_labels(&labels).await?;
                tracing::info!(%label, "label created because a torrent was put in it");
            }
            labels.options(&label).cloned()
        };

        let id = torrent_id.to_owned();
        let wanted = label.clone();
        let previous = self
            .manager
            .with(move |state| {
                let torrent = state.torrents.get_mut(&id)?;
                let previous = std::mem::replace(&mut torrent.options.label, wanted);
                state.mark_dirty();
                Some(previous)
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        let Some(previous) = previous else {
            return Err(RpcError::new(
                "InvalidTorrentError",
                format!("no such torrent: {torrent_id}"),
            ));
        };

        let changes = options
            .map(|options| options.to_torrent_options())
            .unwrap_or_default();
        // What the label it leaves had imposed goes back to the defaults,
        // unless the new label sets it again: a torrent taken out of a
        // throttled label should not stay throttled.
        let mut dict: Vec<(Value, Value)> = Vec::new();
        if previous != label {
            if let Some(old) = labels.options(&previous) {
                let defaults = self.torrent_defaults().await;
                for (key, _) in old.to_torrent_options() {
                    if changes.iter().any(|(new, _)| *new == key) {
                        continue;
                    }
                    if let Some(value) = default_option(&key, &defaults) {
                        dict.push((Value::Str(key), value));
                    }
                }
            }
        }
        dict.extend(
            changes
                .into_iter()
                .map(|(key, value)| (Value::Str(key), json_to_value(&value))),
        );
        if !dict.is_empty() {
            self.apply_torrent_options(vec![torrent_id.to_owned()], Value::Dict(dict))
                .await?;
        }
        Ok(())
    }

    /// Takes a label off every torrent that carries it.
    async fn clear_label(&self, label: &str) -> usize {
        let wanted = label.to_owned();
        self.manager
            .with(move |state| {
                let mut cleared = 0;
                for torrent in state.torrents.values_mut() {
                    if torrent.options.label == wanted {
                        torrent.options.label.clear();
                        cleared += 1;
                    }
                }
                if cleared > 0 {
                    state.mark_dirty();
                }
                cleared
            })
            .await
            .unwrap_or(0)
    }

    /// Imposes a label's options on everything already in it.
    async fn apply_label_options(&self, label: &str, options: &crate::features::label::Options) {
        let changes = options.to_torrent_options();
        if changes.is_empty() {
            return;
        }

        let wanted = label.to_owned();
        let ids = self
            .manager
            .with(move |state| {
                state
                    .torrents
                    .values()
                    .filter(|torrent| torrent.options.label == wanted)
                    .map(|torrent| torrent.id.clone())
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();

        if ids.is_empty() {
            return;
        }
        let dict = Value::Dict(
            changes
                .into_iter()
                .map(|(key, value)| (Value::Str(key), json_to_value(&value)))
                .collect(),
        );
        if let Err(err) = self.apply_torrent_options(ids, dict).await {
            tracing::warn!(%label, error = %err.message, "could not apply a label's options");
        }
    }

    /// The options a new torrent starts from, out of the configuration.
    ///
    /// Deluge builds this dictionary in `core.add_torrent_file` and every
    /// client relies on it: the preferences window's "Add Torrent Options",
    /// the per-torrent bandwidth limits and the seeding rules are all defaults
    /// for the next torrent rather than settings of their own. This daemon
    /// started every torrent from a constant instead, so seventeen settings
    /// were stored and never read.
    ///
    /// Public because a watched directory adds torrents without an RPC call
    /// ever arriving, and a torrent from a watched directory gets the same
    /// defaults as one added by hand.
    pub async fn torrent_defaults(&self) -> TorrentOptions {
        let config = self.config.lock().await;
        let mut options = TorrentOptions::default();

        if let Some(path) = config.string("download_location") {
            if !path.is_empty() {
                options.save_path = Some(path.to_owned());
            }
        }
        options.paused = config.boolean("add_paused").unwrap_or(false);
        options.auto_managed = config.boolean("auto_managed").unwrap_or(true);
        if config.boolean("pre_allocate_storage").unwrap_or(false) {
            options.storage_mode = "allocate".to_owned();
        }
        options.prioritize_first_last = config
            .boolean("prioritize_first_last_pieces")
            .unwrap_or(false);
        options.sequential_download = config.boolean("sequential_download").unwrap_or(false);
        options.super_seeding = config.boolean("super_seeding").unwrap_or(false);
        options.shared = config.boolean("shared").unwrap_or(false);

        options.move_completed = config.boolean("move_completed").unwrap_or(false);
        if let Some(path) = config.string("move_completed_path") {
            if !path.is_empty() {
                options.move_completed_path = Some(path.to_owned());
            }
        }

        options.stop_at_ratio = config.boolean("stop_seed_at_ratio").unwrap_or(false);
        options.stop_ratio = config.number("stop_seed_ratio").unwrap_or(2.0);
        options.remove_at_ratio = config.boolean("remove_seed_at_ratio").unwrap_or(false);

        options.max_connections = config.integer("max_connections_per_torrent").unwrap_or(-1);
        options.max_upload_slots = config.integer("max_upload_slots_per_torrent").unwrap_or(-1);
        options.max_download_speed = config
            .number("max_download_speed_per_torrent")
            .unwrap_or(-1.0);
        options.max_upload_speed = config
            .number("max_upload_speed_per_torrent")
            .unwrap_or(-1.0);

        options
    }

    /// Adds a torrent and remembers its options.
    ///
    /// Public because a watched directory adds torrents without an RPC call
    /// ever arriving, and it has to go through exactly the same path as one
    /// that did.
    pub async fn add(
        &self,
        mut request: AddTorrent,
        options: TorrentOptions,
    ) -> Result<Value, RpcError> {
        // A torrent with no save path of its own goes where the config says.
        if request.save_path.is_empty() {
            let config = self.config.lock().await;
            request.save_path = config
                .string("download_location")
                .unwrap_or_default()
                .to_owned();
        }
        if request.save_path.is_empty() {
            return Err(RpcError::invalid_argument("no download location is set"));
        }

        // `add_paused` is in the defaults every caller starts from now, so a
        // client that asks for a running torrent gets one even when the
        // configuration says otherwise. That is Deluge's order: the dictionary
        // the client sends is applied over the configured defaults.
        let mut options = options;
        options.save_path = Some(request.save_path.clone());
        request.flags = request
            .flags
            .set_to(flags::PAUSED, options.paused)
            .set_to(flags::AUTO_MANAGED, options.auto_managed);

        let stored = options.clone();
        // Kept so the torrent can be restored after a restart. Without it a
        // torrent added from a file comes back as nothing at all.
        let torrent_file = request.torrent_file.clone();
        // For the log line once the add is done. Hash and details only, never
        // the torrent's name.
        let source = if torrent_file.is_empty() {
            "magnet"
        } else {
            "file"
        };
        let (log_path, log_label, log_paused) = (
            request.save_path.clone(),
            options.label.clone(),
            options.paused,
        );
        // Known before the add for a file, so a refusal can say which torrent.
        let known =
            redeluge_libtorrent::Session::torrent_file_info_hash(&torrent_file).unwrap_or_default();

        // Read before the session is locked, because both want the config.
        let (queue_to_top, keep_a_copy, identity) = {
            let config = self.config.lock().await;
            (
                config.boolean("queue_new_to_top").unwrap_or(false),
                config
                    .boolean("copy_torrent_file")
                    .unwrap_or(false)
                    .then(|| {
                        config
                            .string("torrentfiles_location")
                            .unwrap_or_default()
                            .to_owned()
                    }),
                // Drawn here, once, for this torrent. In every mode but
                // `rotate` this is the same answer the session already has and
                // applying it again costs a settings pack nobody notices.
                rotates(&config).then(|| prefs::identity_settings(&config)),
            )
        };
        let copy_name = stored.filename.clone();

        let id = self
            .manager
            .with(move |state| {
                // Before the add, and inside the same turn of the session
                // thread, because libtorrent builds this torrent's peer id
                // from the fingerprint as it stands at the moment of the add.
                // Anything between the two would hand this torrent the
                // identity drawn for the next one.
                if let Some(identity) = identity {
                    if let Err(err) = state.session.apply_settings(&identity) {
                        tracing::warn!(error = %err,
                            "could not draw an identity for this torrent; it takes the last one");
                    }
                }

                let id = state.session.add_torrent(&request)?;

                // Banned. Refused unless the *arr of the label it was banned
                // under asks to hear about returns: then it is taken in, held,
                // and reported like a new ban below. Refused means taken
                // straight back out with its files left alone: nothing was
                // downloaded, and a torrent added over files already on disk
                // must not cost them.
                let mut returned = None;
                if let Some(entry) = state.banned.torrents.get(&id) {
                    let reports = state
                        .arr
                        .target(&entry.label)
                        .is_some_and(|target| target.report_returns);
                    if !reports {
                        let reason = entry.reason.clone();
                        let _ = state.session.remove_torrent(&id, false);
                        return Ok(Err(reason));
                    }
                    returned = Some(entry.reason.clone());
                }

                if !torrent_file.is_empty() {
                    let path = crate::manager::torrent_file_path(&state.state_dir(), &id);
                    if let Err(err) = std::fs::create_dir_all(state.state_dir())
                        .and_then(|()| std::fs::write(&path, &torrent_file))
                    {
                        tracing::error!(torrent = %id, error = %err,
                            "could not store the torrent file; it will not survive a restart");
                    }
                }

                // The user's own copy, which is a different thing from the one
                // above: that one is the daemon's, under the state directory,
                // and is deleted with the torrent.
                if let (Some(directory), false) = (&keep_a_copy, torrent_file.is_empty()) {
                    copy_torrent_file(directory, &copy_name, &id, &torrent_file);
                }

                // Limits and flags that only `core.set_torrent_options` used to
                // apply, so a torrent added with them ran without them until
                // something set them again.
                apply_limits(state, &id, &stored);

                if queue_to_top {
                    let _ = state.session.queue_top(&id);
                }

                let mut stored = stored;
                stored.torrent_id = id.clone();
                state
                    .torrents
                    .insert(id.clone(), Torrent::new(id.clone(), stored));
                if let Some(reason) = returned {
                    crate::banned::returned(state, &id, &reason);
                }
                state.mark_dirty();
                let _ = state.save_state();
                Ok::<Result<String, String>, redeluge_libtorrent::Error>(Ok(id))
            })
            .await;
        let id = match id {
            Ok(Ok(Ok(id))) => id,
            Ok(Ok(Err(reason))) => {
                tracing::warn!(torrent = %known, source, reason = %reason, "torrent refused: banned");
                return Err(RpcError::new(
                    "AddTorrentError",
                    format!("{BANNED}{reason}"),
                ));
            }
            Ok(Err(err)) => {
                tracing::warn!(torrent = %known, source, error = %err, "could not add a torrent");
                return Err(RpcError::invalid_argument(err.to_string()));
            }
            Err(err) => {
                tracing::error!(torrent = %known, source, error = %err, "could not add a torrent");
                return Err(RpcError::invalid_argument(err.to_string()));
            }
        };
        tracing::info!(torrent = %id, source, save_path = %log_path, label = %log_label,
            paused = log_paused, "torrent added");

        self.manager.announce(Event::TorrentAdded {
            torrent_id: id.clone(),
            from_state: false,
        });
        Ok(Value::Str(id))
    }

    /// Builds a `.torrent`, writes it where it was asked for, and seeds it.
    ///
    /// The whole of what both create methods do; they differ only in whether
    /// they wait for it. Hashing reads every byte of the content, so it goes to
    /// a blocking thread: on the async runtime it would stall every other
    /// client for as long as the content takes to read.
    pub async fn build_torrent(
        &self,
        request: maketorrent::Request,
        watching: impl Fn(i64, i64) + Send + 'static,
    ) -> Result<maketorrent::Outcome, RpcError> {
        let name = request.name();
        let parent = request.parent();
        let manager = self.manager.clone();
        let build = request.build.clone();

        let torrent_file =
            tokio::task::spawn_blocking(move || maketorrent::build(&build, &manager, watching))
                .await
                .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                .map_err(RpcError::invalid_argument)?;

        // The infohash comes from libtorrent parsing what was just written,
        // rather than from this daemon re-reading its own bencode, because it
        // has no bencode decoder and this is the number the swarm will use.
        let info_hash = redeluge_libtorrent::Session::torrent_file_info_hash(&torrent_file)
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        let mut written_to = None;
        if let Some(target) = &request.target {
            // Blocking, like every other write in this daemon: a `.torrent` is
            // a few megabytes at the very most, and it has just been preceded
            // by minutes of hashing.
            std::fs::write(target, &torrent_file).map_err(|err| {
                RpcError::invalid_argument(format!("could not write {target}: {err}"))
            })?;
            written_to = Some(target.clone());
        }

        let mut torrent_id = None;
        if request.add_to_session {
            let mut add = AddTorrent::from_file(torrent_file.clone(), parent.clone());
            // Every piece was hashed a moment ago. Seed mode tells libtorrent
            // to trust that rather than read the whole content a second time,
            // which for a large directory is the difference between seeding now
            // and seeding in ten minutes.
            add.flags = add.flags.set_to(flags::SEED_MODE, true);

            let mut options = self.torrent_defaults().await;
            options.save_path = Some(parent.clone());
            options.filename = format!("{name}.torrent");
            // Whatever `add_paused` says. Asking for a torrent to be created
            // and added is asking for it to be seeded; a paused one seeds
            // nothing and the tracker never hears of it.
            options.paused = false;

            match self.add(add, options).await {
                Ok(Value::Str(id)) => torrent_id = Some(id),
                Ok(_) => {}
                // The file is built and possibly written; failing the whole
                // call over the add would throw that away. The caller is told
                // by the absent id, and the reason is in the log.
                Err(err) => tracing::warn!(
                    error = %err.message,
                    "the torrent was created but could not be added"
                ),
            }
        }

        Ok(maketorrent::Outcome {
            name,
            info_hash,
            torrent_file,
            written_to,
            torrent_id,
        })
    }
}

/// Whether the identity is drawn anew for each torrent added.
///
/// Read from the configuration rather than remembered, because the mode can
/// change between two adds and the second one should honour it.
fn rotates(config: &Config) -> bool {
    crate::features::identity::Settings::from_config(config.get("identity"))
        .sane()
        .rotates()
}

fn string_arg(args: &[Value], index: usize, what: &str) -> Result<String, RpcError> {
    args.get(index)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_argument(format!("{what} is required")))
}

fn bytes_arg(args: &[Value], index: usize, what: &str) -> Result<Vec<u8>, RpcError> {
    match args.get(index) {
        Some(Value::Bytes(raw)) => Ok(raw.clone()),
        // Clients that cannot send raw bytes send base64 text, which is what
        // the Web UI does when it forwards an uploaded file.
        Some(Value::Str(text)) => base64_decode(text)
            .ok_or_else(|| RpcError::invalid_argument(format!("{what} is not valid base64"))),
        _ => Err(RpcError::invalid_argument(format!("{what} is required"))),
    }
}

/// Minimal base64, because one decode does not justify a dependency.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [255u8; 256];
    for (index, byte) in TABLE.iter().enumerate() {
        lookup[*byte as usize] = index as u8;
    }

    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;

    for byte in text.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let value = lookup[byte as usize];
        if value == 255 {
            return None;
        }
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn torrent_ids(args: &[Value], index: usize) -> Vec<String> {
    match args.get(index) {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Some(Value::Str(single)) => vec![single.clone()],
        _ => Vec::new(),
    }
}

/// The keys a client asked for, or all of them when it asked for none.
fn wanted_keys(args: &[Value], index: usize) -> Option<Vec<String>> {
    match args.get(index) {
        Some(Value::List(items)) if !items.is_empty() => Some(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
        ),
        _ => None,
    }
}

fn filtered(
    mut status: BTreeMap<String, Value>,
    keys: &Option<Vec<String>>,
) -> Vec<(Value, Value)> {
    match keys {
        None => status
            .into_iter()
            .map(|(key, value)| (Value::Str(key), value))
            .collect(),
        // Taken out of the map rather than copied out of it. Most of a status
        // is strings, and this runs once per torrent per poll: cloning meant
        // every name, path and tracker in the library was allocated twice to
        // answer once. A key named twice is answered once, which is what `get`
        // did too for every key but the repeat.
        Some(wanted) => wanted
            .iter()
            .filter_map(|key| {
                status
                    .remove(key)
                    .map(|value| (Value::Str(key.clone()), value))
            })
            .collect(),
    }
}

#[async_trait]
impl Rpc for Core {
    fn auth_level(&self, method: &str) -> Option<AuthLevel> {
        // The plugin's methods are not in the contract, which was extracted
        // from the daemon core. They take the level the plugin gave them,
        // which is the ordinary one: reading a label list is not privileged,
        // and changing one is no more privileged than changing any other
        // torrent option.
        if PLUGIN_METHODS.contains(&method) {
            return Some(
                if method.starts_with("label.get") || method == "core.get_enabled_plugins" {
                    AuthLevel::ReadOnly
                } else {
                    AuthLevel::Normal
                },
            );
        }
        // Reading what the daemon did to its own torrents is reading, and a
        // read-only account is entitled to know why something it can see is
        // paused. The few that are more than that are listed on their own.
        // Deleting whatever the daemon's user can write, anywhere, is more
        // than any torrent operation, and gets the level of the daemon itself.
        // Writing an *arr's API key, and sending the stored one to an address
        // the caller chooses, are both handing out a secret.
        if method == "redeluge.delete_orphans"
            || method == "redeluge.set_arr"
            || method == "redeluge.test_arr"
        {
            return Some(AuthLevel::Admin);
        }
        if REDELUGE_METHODS.contains(&method) {
            return Some(if REDELUGE_PRIVILEGED_METHODS.contains(&method) {
                AuthLevel::Normal
            } else {
                AuthLevel::ReadOnly
            });
        }
        // core.get_auth_levels_mappings is level 0 in the Python daemon, which
        // makes it reachable before a client has proved anything. Raised here,
        // as the phase 0 report said it should be.
        if method == "core.get_auth_levels_mappings" {
            return Some(AuthLevel::ReadOnly);
        }
        Contract::get()
            .method(method)
            .filter(|entry| entry.transport == Transport::Daemon)
            .and_then(|entry| AuthLevel::from_i64(entry.auth_level.as_u8().into()))
    }

    fn method_list(&self) -> Vec<String> {
        let mut methods: Vec<String> = Contract::get()
            .methods_for(Transport::Daemon)
            .map(|entry| entry.name.clone())
            .collect();
        // A Deluge daemon advertises its plugins' methods too, and this one
        // answers the Label plugin's. Leaving them out would be the same lie
        // in the other direction: a client that reads the list would not find
        // what it can call.
        methods.extend(PLUGIN_METHODS.iter().map(|name| (*name).to_owned()));
        methods.extend(REDELUGE_METHODS.iter().map(|name| (*name).to_owned()));
        methods.sort();
        methods
    }

    fn version(&self) -> String {
        REPORTED_VERSION.to_owned()
    }

    async fn authenticate(&self, username: &str, password: &str) -> Result<AuthLevel, RpcError> {
        let mut auth = self.auth.lock().await;
        auth.authorize(username, password).map_err(|err| match err {
            crate::auth::Error::UnknownAccount(_) => RpcError::bad_login("Username does not exist"),
            crate::auth::Error::BadPassword => RpcError::bad_login("Password does not match"),
            other => RpcError::new("AuthManagerError", other.to_string()),
        })
    }

    async fn disconnected(&self, session_id: i64) {
        tracing::debug!(session_id, "client gone");
    }

    async fn set_event_interest(&self, _session_id: i64, _events: Vec<String>) {}

    async fn call(
        &self,
        context: &CallContext,
        method: &str,
        args: Vec<Value>,
        _kwargs: Vec<(Value, Value)>,
    ) -> Result<Value, RpcError> {
        match method {
            // ------------------------------------------------------ the daemon
            "daemon.get_version" => Ok(Value::Str(REPORTED_VERSION.to_owned())),
            "daemon.shutdown" => {
                tracing::info!(by = %context.username, "shutdown requested");
                self.shutdown.notify_waiters();
                Ok(Value::None)
            }

            // ------------------------------------------------------- adding
            "core.add_torrent_file" | "core.add_torrent_file_async" => {
                let filename = string_arg(&args, 0, "a filename")?;
                let dump = bytes_arg(&args, 1, "the torrent file")?;
                let options = options_from(args.get(2), self.torrent_defaults().await);
                let mut stored = options.clone();
                stored.filename = filename;
                self.add(AddTorrent::from_file(dump, String::new()), stored)
                    .await
            }
            "core.add_torrent_magnet" => {
                let uri = string_arg(&args, 0, "a magnet uri")?;
                let mut stored = options_from(args.get(1), self.torrent_defaults().await);
                stored.magnet = Some(uri.clone());
                self.add(AddTorrent::from_magnet(uri, String::new()), stored)
                    .await
            }

            // ------------------------------------------------------ removing
            "core.remove_torrent" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let with_data = args.get(1).and_then(Value::as_bool).unwrap_or(false);
                self.remove_one(&id, with_data).await?;
                Ok(Value::Bool(true))
            }

            // ------------------------------------------------------ control
            "core.pause_torrent" | "core.resume_torrent" => {
                let pause = method == "core.pause_torrent";
                let ids = match args.first() {
                    Some(Value::List(_)) => torrent_ids(&args, 0),
                    Some(Value::Str(single)) => vec![single.clone()],
                    _ => return Err(RpcError::invalid_argument("a torrent id is required")),
                };
                tracing::info!(torrents = ?ids, by = %context.username,
                    "{}", if pause { "paused" } else { "resumed" });

                self.manager
                    .with(move |state| {
                        for id in ids {
                            // A banned torrent stays held until its ban is
                            // lifted: see `banned.rs`.
                            if !pause && state.banned.contains(&id) {
                                continue;
                            }
                            // Pausing by hand also turns off auto-management,
                            // or the queue would start it again immediately.
                            // Resuming by hand ends any hold the idle rule
                            // had on this torrent. The person asked for it to
                            // run; a rule that put it back a moment later
                            // would be arguing with them.
                            if !pause {
                                if let Some(torrent) = state.torrents.get_mut(&id) {
                                    torrent.options.idle_resume_at = 0.0;
                                    // The disk-space hold ends here too, so it
                                    // is not counted as held while it runs. If
                                    // the disk is still full that rule takes it
                                    // again on its next pass, which is the one
                                    // case where a rule should win: there is
                                    // nowhere to write what it would download.
                                    torrent.options.space_paused = false;
                                }
                            }
                            let change = FlagChange::new()
                                .set_to(flags::PAUSED, pause)
                                .set_to(flags::AUTO_MANAGED, !pause);
                            let _ = state.session.set_flags(&id, change);
                            if let Some(torrent) = state.torrents.get_mut(&id) {
                                torrent.options.paused = pause;
                                torrent.options.auto_managed = !pause;
                            }
                        }
                        state.mark_dirty();
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.pause_session" | "core.resume_session" => {
                self.set_session_paused(method == "core.pause_session")
                    .await
                    .map_err(RpcError::invalid_argument)?;
                Ok(Value::None)
            }

            "core.is_session_paused" => {
                let paused = self
                    .manager
                    .with(|state| state.session_paused)
                    .await
                    .unwrap_or(false);
                Ok(Value::Bool(paused))
            }

            "core.force_recheck" => {
                let ids = torrent_ids(&args, 0);
                let by = context.username.clone();
                self.manager
                    .with(move |state| {
                        for id in ids {
                            match state.session.force_recheck(&id) {
                                Ok(()) => tracing::info!(torrent = %id, %by, "recheck started"),
                                Err(err) => tracing::warn!(torrent = %id, error = %err,
                                    "could not start a recheck"),
                            }
                        }
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.force_reannounce" => {
                let ids = torrent_ids(&args, 0);
                self.manager
                    .with(move |state| {
                        for id in ids {
                            let _ = state.session.force_reannounce(&id, 0);
                        }
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.move_storage" => {
                let ids = torrent_ids(&args, 0);
                let destination = string_arg(&args, 1, "a destination")?;
                let by = context.username.clone();
                self.manager
                    .with(move |state| {
                        for id in ids {
                            match state.session.move_storage(&id, &destination) {
                                Ok(()) => {
                                    tracing::info!(torrent = %id, to = %destination, %by,
                                        "moving files");
                                    if let Some(torrent) = state.torrents.get_mut(&id) {
                                        torrent.moving_to = Some(destination.clone());
                                    }
                                }
                                Err(err) => tracing::warn!(torrent = %id, to = %destination,
                                    error = %err, "could not start a move"),
                            }
                        }
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.queue_top" | "core.queue_up" | "core.queue_down" | "core.queue_bottom" => {
                let ids = torrent_ids(&args, 0);
                let which = method.to_owned();
                self.manager
                    .with(move |state| {
                        for id in ids {
                            let _ = match which.as_str() {
                                "core.queue_top" => state.session.queue_top(&id),
                                "core.queue_up" => state.session.queue_up(&id),
                                "core.queue_down" => state.session.queue_down(&id),
                                _ => state.session.queue_bottom(&id),
                            };
                        }
                        // The saved list is in queue order; see `save_state`.
                        state.mark_dirty();
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                self.manager.announce(Event::TorrentQueueChanged);
                Ok(Value::None)
            }

            "core.rename_files" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let renames: Vec<(i64, String)> = args
                    .get(1)
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                let pair = item.as_list()?;
                                Some((pair.first()?.as_i64()?, pair.get(1)?.as_str()?.to_owned()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                self.manager
                    .with(move |state| {
                        for (index, name) in renames {
                            let _ = state.session.rename_file(&id, index as i32, &name);
                        }
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.set_torrent_options" => {
                let ids = torrent_ids(&args, 0);
                let options = args.get(1).cloned().unwrap_or(Value::Dict(Vec::new()));
                self.apply_torrent_options(ids, options).await
            }

            // Deluge deprecated these in favour of set_torrent_options and kept
            // them working. Every one is that call with a single key, so they
            // are written as such rather than duplicated.
            "core.set_torrent_max_connections"
            | "core.set_torrent_max_upload_slots"
            | "core.set_torrent_max_upload_speed"
            | "core.set_torrent_max_download_speed"
            | "core.set_torrent_prioritize_first_last"
            | "core.set_torrent_auto_managed"
            | "core.set_torrent_stop_at_ratio"
            | "core.set_torrent_stop_ratio"
            | "core.set_torrent_remove_at_ratio"
            | "core.set_torrent_move_completed"
            | "core.set_torrent_move_completed_path"
            | "core.set_torrent_file_priorities" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let value = args
                    .get(1)
                    .cloned()
                    .ok_or_else(|| RpcError::invalid_argument("a value is required"))?;
                let key = method
                    .strip_prefix("core.set_torrent_")
                    .expect("matched above");
                // One exception to the naming: the option is called
                // prioritize_first_last_pieces.
                let key = if key == "prioritize_first_last" {
                    "prioritize_first_last_pieces"
                } else {
                    key
                };

                self.apply_torrent_options(
                    vec![id],
                    Value::Dict(vec![(Value::Str(key.to_owned()), value)]),
                )
                .await
            }

            "core.set_torrent_trackers" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let trackers: Vec<(String, u8)> = args
                    .get(1)
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                let url = item.get("url")?.as_str()?.to_owned();
                                let tier = item
                                    .get("tier")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0)
                                    .clamp(0, 255) as u8;
                                Some((url, tier))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let stored = trackers.clone();
                self.manager
                    .with(move |state| {
                        let urls: Vec<String> =
                            trackers.iter().map(|(url, _)| url.clone()).collect();
                        let tiers: Vec<u8> = trackers.iter().map(|(_, tier)| *tier).collect();
                        let _ = state.session.replace_trackers(&id, &urls, &tiers);
                        state.forget_trackers(&id);
                        if let Some(torrent) = state.torrents.get_mut(&id) {
                            torrent.options.trackers = stored
                                .into_iter()
                                .map(|(url, tier)| crate::torrent::TrackerOption { url, tier })
                                .collect();
                        }
                        state.mark_dirty();
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.connect_peer" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let ip = string_arg(&args, 1, "an ip address")?;
                let port = args
                    .get(2)
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcError::invalid_argument("a port is required"))?;

                self.manager
                    .with(move |state| {
                        state
                            .session
                            .connect_peer(&id, &ip, port.clamp(0, 65535) as u16)
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "core.get_magnet_uri" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let uri = self
                    .manager
                    .with(move |state| {
                        let torrent = state.torrents.get(&id)?;
                        torrent.options.magnet.clone().or_else(|| {
                            // A torrent added from a file still has a magnet:
                            // the infohash is all a magnet needs.
                            Some(format!("magnet:?xt=urn:btih:{}", torrent.id))
                        })
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(uri.map(Value::Str).unwrap_or(Value::None))
            }

            "core.get_proxy" => {
                let config = self.config.lock().await;
                Ok(config
                    .get("proxy")
                    .map(json_to_value)
                    .unwrap_or(Value::Dict(Vec::new())))
            }

            "core.get_ssl_listen_port" => {
                let config = self.config.lock().await;
                let port = config
                    .get("ssl_listen_ports")
                    .and_then(|value| value.as_array())
                    .and_then(|ports| ports.first())
                    .and_then(|port| port.as_i64())
                    .unwrap_or(0);
                Ok(Value::Int(port))
            }

            // The plural forms, which every client uses for a multi-selection.
            "core.pause_torrents" => {
                Box::pin(self.call(context, "core.pause_torrent", args, _kwargs)).await
            }
            "core.resume_torrents" => {
                Box::pin(self.call(context, "core.resume_torrent", args, _kwargs)).await
            }
            "core.remove_torrents" => {
                let ids = torrent_ids(&args, 0);
                let with_data = args.get(1).and_then(Value::as_bool).unwrap_or(false);

                // Deluge returns the ones it could not remove, so a client can
                // say which failed rather than just that something did.
                let mut failures = Vec::new();
                for id in ids {
                    let single = vec![Value::Str(id.clone()), Value::Bool(with_data)];
                    if let Err(err) =
                        Box::pin(self.call(context, "core.remove_torrent", single, Vec::new()))
                            .await
                    {
                        failures.push(Value::List(vec![Value::Str(id), Value::Str(err.message)]));
                    }
                }
                Ok(Value::List(failures))
            }

            "core.add_torrent_files" => {
                // Each entry is (filename, filedump, options).
                let files = args
                    .first()
                    .and_then(Value::as_list)
                    .ok_or_else(|| {
                        RpcError::invalid_argument("a list of torrent files is required")
                    })?
                    .to_vec();

                let mut failures = Vec::new();
                for entry in files {
                    let Some(fields) = entry.as_list() else {
                        continue;
                    };
                    let single = fields.to_vec();
                    if let Err(err) =
                        Box::pin(self.call(context, "core.add_torrent_file", single, Vec::new()))
                            .await
                    {
                        failures.push(Value::List(vec![
                            fields.first().cloned().unwrap_or(Value::None),
                            Value::Str(err.message),
                        ]));
                    }
                }
                Ok(Value::List(failures))
            }

            "core.rename_folder" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let old = string_arg(&args, 1, "the current folder")?;
                let new = string_arg(&args, 2, "the new folder")?;

                // libtorrent has no folder rename: a folder is a prefix on file
                // paths, so this renames every file under it.
                let renamed = {
                    let (id, old, new) = (id.clone(), old.clone(), new.clone());
                    self.manager
                        .with(move |state| {
                            let files = state.session.files(&id).unwrap_or_default();
                            let prefix = old.trim_end_matches('/').to_owned() + "/";
                            let mut count = 0;
                            for file in files {
                                if let Some(rest) = file.path.strip_prefix(&prefix) {
                                    let target = format!("{}/{rest}", new.trim_end_matches('/'));
                                    if state.session.rename_file(&id, file.index, &target).is_ok() {
                                        count += 1;
                                    }
                                }
                            }
                            count
                        })
                        .await
                        .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                };

                if renamed == 0 {
                    return Err(RpcError::invalid_argument(format!("no files under {old}")));
                }
                self.manager.announce(Event::TorrentFolderRenamed {
                    torrent_id: id,
                    old,
                    new,
                });
                Ok(Value::None)
            }

            "core.glob" => {
                // Used by the path chooser to complete a directory.
                let pattern = string_arg(&args, 0, "a path")?;
                Ok(Value::List(glob_directory(&pattern)))
            }

            // What the create dialog browses with. Deliberately not a change to
            // `core.get_completion_paths`: that one's shape is Deluge's and a
            // client written against it would not survive a new one.
            "redeluge.list_directory" => {
                let path = args.first().and_then(Value::as_str).unwrap_or("/");
                Ok(list_directory(path))
            }

            // ---------------------------------------------- banned torrents
            // See `banned.rs` and `arr.rs`.
            "redeluge.get_banned" => {
                let entries = self
                    .manager
                    .with(|state| {
                        let mut entries: Vec<_> = state
                            .banned
                            .torrents
                            .iter()
                            .map(|(hash, entry)| {
                                (
                                    hash.clone(),
                                    entry.clone(),
                                    state.torrents.contains_key(hash),
                                )
                            })
                            .collect();
                        entries.sort_by(|a, b| b.1.at.total_cmp(&a.1.at));
                        entries
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::List(
                    entries
                        .into_iter()
                        .map(|(hash, entry, present)| banned_value(&hash, &entry, present))
                        .collect(),
                ))
            }
            // Bans, tells the label's *arr if it is set up to be told, then
            // deletes the torrent and its files. The order matters: an *arr
            // finds the download in its queue by the client still having it.
            "redeluge.ban_torrents" => {
                let ids = torrent_ids(&args, 0);
                let reason = args
                    .get(1)
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "banned by hand".to_owned());
                let delete = args.get(2).and_then(Value::as_bool).unwrap_or(true);
                let at = crate::features::now();

                let mut answers = Vec::new();
                for id in ids {
                    let (present, sends) = self
                        .manager
                        .with({
                            let (id, reason) = (id.clone(), reason.clone());
                            move |state| {
                                let label = state
                                    .torrents
                                    .get(&id)
                                    .map(|torrent| torrent.options.label.clone())
                                    .unwrap_or_default();
                                let sends = state.arr.sends(&label);
                                crate::banned::ban(state, &id, &reason, sends, at);
                                if let Some(entry) = state.banned.torrents.get_mut(&id) {
                                    // Already banned by a tracker: this is
                                    // somebody's decision now.
                                    entry.reason = reason.clone();
                                }
                                // Held until it is removed below, so it does
                                // not download while the *arr is asked.
                                if let Some(torrent) = state.torrents.get_mut(&id) {
                                    torrent.forced_error =
                                        Some(crate::banned::held_message(&reason));
                                    crate::banned::hold(state, &id);
                                }
                                let _ = state.banned.save(&state.config_dir);
                                (state.torrents.contains_key(&id), sends)
                            }
                        })
                        .await
                        .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                    tracing::info!(torrent = %id, by = %context.username, "banned");

                    let arr = if sends {
                        Some(self.tell_arr(&id, true).await)
                    } else {
                        None
                    };
                    let removed = present && self.remove_one(&id, delete).await.is_ok();
                    let mut pairs = vec![
                        (Value::Str("id".into()), Value::Str(id)),
                        (Value::Str("removed".into()), Value::Bool(removed)),
                    ];
                    if let Some(arr) = arr {
                        pairs.push((Value::Str("arr".into()), arr_outcome_value(&arr)));
                    }
                    answers.push(Value::Dict(pairs));
                }
                Ok(Value::List(answers))
            }
            "redeluge.unban_torrents" => {
                let hashes = torrent_ids(&args, 0);
                let lifted = self
                    .manager
                    .with(move |state| crate::banned::unban(state, &hashes))
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::Int(lifted as i64))
            }
            // Tells the *arr now, whatever the label's switch says: somebody
            // pressed Send.
            "redeluge.send_banned" => {
                let mut answers = Vec::new();
                for hash in torrent_ids(&args, 0) {
                    let outcome = self.tell_arr(&hash, false).await;
                    answers.push(Value::Dict(vec![
                        (Value::Str("id".into()), Value::Str(hash)),
                        (Value::Str("arr".into()), arr_outcome_value(&outcome)),
                    ]));
                }
                Ok(Value::List(answers))
            }
            // A label's instance, without its key: only whether there is one.
            "redeluge.get_arr" => {
                let label = string_arg(&args, 0, "a label")?;
                let target = self
                    .manager
                    .with(move |state| state.arr.labels.get(&label).cloned())
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                    .unwrap_or_default();
                Ok(Value::Dict(vec![
                    (Value::Str("url".into()), Value::Str(target.url)),
                    (
                        Value::Str("has_key".into()),
                        Value::Bool(!target.api_key.is_empty()),
                    ),
                    (
                        Value::Str("send_blocklist".into()),
                        Value::Bool(target.send_blocklist),
                    ),
                    (
                        Value::Str("report_returns".into()),
                        Value::Bool(target.report_returns),
                    ),
                ]))
            }
            // An empty key keeps the stored one; an empty address forgets
            // the instance.
            "redeluge.set_arr" | "redeluge.test_arr" => {
                let label = string_arg(&args, 0, "a label")?;
                let given = args.get(1).cloned().unwrap_or(Value::Dict(Vec::new()));
                let text = |key: &str| {
                    given
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                };
                let mut target = crate::arr::Target {
                    url: text("url"),
                    api_key: text("api_key"),
                    send_blocklist: given
                        .get("send_blocklist")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    report_returns: given
                        .get("report_returns")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let test = method == "redeluge.test_arr";
                let target = self
                    .manager
                    .with(move |state| {
                        if target.api_key.is_empty() {
                            if let Some(stored) = state.arr.labels.get(&label) {
                                target.api_key = stored.api_key.clone();
                            }
                        }
                        if !test {
                            if target.url.is_empty() {
                                state.arr.labels.remove(&label);
                            } else {
                                state.arr.labels.insert(label, target.clone());
                            }
                            if let Err(err) = state.arr.save(&state.config_dir) {
                                tracing::warn!(error = %err, "could not save the *arr settings");
                            }
                        }
                        target
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                if !test {
                    return Ok(Value::None);
                }
                if !target.usable() {
                    return Err(RpcError::invalid_argument(
                        "an address and an API key are needed",
                    ));
                }
                crate::arr::identify(crate::features::http_client(), &target)
                    .await
                    .map(Value::Str)
                    .map_err(RpcError::invalid_argument)
            }

            // What is in a directory that no torrent accounts for, and deleting
            // it. See `cleanup.rs`.
            "redeluge.get_orphans" => {
                let path = string_arg(&args, 0, "a path")?;
                crate::cleanup::directory(&path).map_err(RpcError::invalid_argument)?;
                let dir = std::path::PathBuf::from(&path);
                let claimed = self
                    .manager
                    .with({
                        let dir = dir.clone();
                        move |state| crate::cleanup::claimed_in(state, &dir)
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                // Sizing a directory walks all of it.
                let found =
                    tokio::task::spawn_blocking(move || crate::cleanup::orphans(&dir, &claimed))
                        .await
                        .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                        .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::List(
                    found
                        .into_iter()
                        .map(|orphan| {
                            Value::Dict(vec![
                                (Value::Str("name".into()), Value::Str(orphan.name)),
                                (
                                    Value::Str("kind".into()),
                                    Value::Str(
                                        if orphan.directory { "dir" } else { "file" }.into(),
                                    ),
                                ),
                                (Value::Str("size".into()), Value::Int(orphan.size)),
                            ])
                        })
                        .collect(),
                ))
            }
            "redeluge.delete_orphans" => {
                let path = string_arg(&args, 0, "a path")?;
                crate::cleanup::directory(&path).map_err(RpcError::invalid_argument)?;
                let names: Vec<String> = args
                    .get(1)
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let dir = std::path::PathBuf::from(&path);
                // Claimed again now, not as of the listing: see `cleanup.rs`.
                let claimed = self
                    .manager
                    .with({
                        let dir = dir.clone();
                        move |state| crate::cleanup::claimed_in(state, &dir)
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                let by = context.username.clone();
                let failed = tokio::task::spawn_blocking(move || {
                    let mut failed = Vec::new();
                    for name in names {
                        match crate::cleanup::delete(&dir, &name, &claimed) {
                            Ok(()) => tracing::info!(%by, dir = %dir.display(),
                                "deleted an orphan: nothing of any torrent's"),
                            Err(reason) => failed.push(Value::Dict(vec![
                                (Value::Str("name".into()), Value::Str(name)),
                                (Value::Str("error".into()), Value::Str(reason)),
                            ])),
                        }
                    }
                    failed
                })
                .await
                .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::List(failed))
            }

            "core.get_completion_paths" => {
                let request = args.first().cloned().unwrap_or(Value::Dict(Vec::new()));
                let path = request
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Value::Dict(vec![
                    (Value::Str("value".into()), Value::Str(path.clone())),
                    (
                        Value::Str("paths".into()),
                        Value::List(glob_directory(&path)),
                    ),
                ]))
            }

            "core.add_torrent_url" => {
                let url = string_arg(&args, 0, "a url")?;
                let options = args.get(2).cloned();
                let dump = fetch(&url).await?;

                let mut stored = options_from(options.as_ref(), self.torrent_defaults().await);
                stored.filename = filename_from_url(&url);
                self.add(AddTorrent::from_file(dump, String::new()), stored)
                    .await
            }

            "core.test_listen_port" => {
                // Deluge asks its own site whether the port is reachable. A
                // failure here means the check could not run, not that the port
                // is closed, so it answers None rather than false.
                let port = self
                    .manager
                    .with(|state| state.session.listen_port())
                    .await
                    .unwrap_or(0);
                if port == 0 {
                    return Ok(Value::None);
                }

                let url = format!("https://deluge-torrent.org/test_port.php?port={port}");
                match fetch(&url).await {
                    Ok(body) => Ok(Value::Bool(body.starts_with(b"1"))),
                    Err(err) => {
                        tracing::debug!(error = %err.message, "port test failed");
                        Ok(Value::None)
                    }
                }
            }

            "core.prefetch_magnet_metadata" => {
                let uri = string_arg(&args, 0, "a magnet uri")?;
                let timeout = args
                    .get(1)
                    .and_then(Value::as_i64)
                    .unwrap_or(30)
                    .clamp(1, 120);
                self.prefetch_metadata(&uri, timeout as u64).await
            }

            // Deluge's own, which answers when the file is finished. A caller
            // that blocks on it blocks its own connection and nothing else,
            // because the daemon serves one call at a time per connection. The
            // Web UI has exactly one connection and uses the method below.
            "core.create_torrent" => {
                let request = maketorrent::Request::from_positional(&args)
                    .map_err(RpcError::invalid_argument)?;
                let wanted_a_file = request.target.is_some();
                let outcome = self.build_torrent(request, |_, _| {}).await?;

                if wanted_a_file {
                    // Deluge answers nothing when it wrote the file, and the
                    // file itself when it did not. Clients branch on that.
                    Ok(Value::None)
                } else {
                    Ok(Value::Bytes(outcome.torrent_file))
                }
            }

            // The same work, started rather than waited for.
            //
            // Answers with a job id as soon as the arguments are known to be
            // good. Progress arrives as `CreateTorrentProgressEvent`, and
            // `redeluge.get_create_torrent` says how it ended.
            "redeluge.create_torrent" => {
                let request = maketorrent::Request::from_options(args.first())
                    .map_err(RpcError::invalid_argument)?;
                let core = self
                    .me
                    .upgrade()
                    .ok_or_else(|| RpcError::invalid_argument("the daemon is shutting down"))?;

                let job = core.creations.start(&request.name());
                let watched = job.clone();
                let watcher = Arc::clone(&core);
                tokio::spawn(async move {
                    let noting = {
                        let core = Arc::clone(&watcher);
                        let job = watched.clone();
                        move |piece, pieces| core.creations.note_progress(&job, piece, pieces)
                    };
                    let state = match core.build_torrent(request, noting).await {
                        Ok(outcome) => maketorrent::State::Done(outcome),
                        Err(err) => maketorrent::State::Failed(err.message.clone()),
                    };
                    core.creations.finish(&watched, state);
                });

                Ok(Value::Str(job))
            }

            "redeluge.get_create_torrent" => {
                let job = string_arg(&args, 0, "a job id")?;
                self.creations
                    .status(&job)
                    .ok_or_else(|| RpcError::invalid_argument("no such torrent is being created"))
            }

            // The finished file, for whoever is going to hand it to a browser.
            //
            // Separate from the status because it is bytes: the Web UI's bridge
            // renders anything that is not text lossily, so it takes this one
            // straight from the wire rather than through the JSON conversion.
            "redeluge.get_created_torrent" => {
                let job = string_arg(&args, 0, "a job id")?;
                match self.creations.file(&job) {
                    Some((_, bytes)) => Ok(Value::Bytes(bytes)),
                    None => Err(RpcError::invalid_argument(
                        "no finished torrent under that job id",
                    )),
                }
            }

            "core.set_ssl_torrent_cert" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let certificate = bytes_arg(&args, 1, "a certificate")?;
                let private_key = bytes_arg(&args, 2, "a private key")?;
                let dh_params = args
                    .get(3)
                    .and_then(|value| match value {
                        Value::Bytes(raw) => Some(raw.clone()),
                        Value::Str(text) => base64_decode(text),
                        _ => None,
                    })
                    .unwrap_or_default();

                self.manager
                    .with(move |state| {
                        state.session.set_ssl_certificate(
                            &id,
                            &certificate,
                            &private_key,
                            &dh_params,
                            "",
                        )
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                Ok(Value::None)
            }

            "daemon.authorized_call" => {
                let wanted = string_arg(&args, 0, "a method name")?;
                let allowed = self
                    .auth_level(&wanted)
                    .map(|required| context.level >= required)
                    .unwrap_or(false);
                Ok(Value::Bool(allowed))
            }

            // -------------------------------------------------------- status
            "core.get_torrent_status" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                let keys = wanted_keys(&args, 1);
                // The peers tab is the only caller that asks for them, and it
                // asks for that key alone.
                let peers = keys
                    .as_ref()
                    .map(|keys| keys.iter().any(|key| key == "peers"))
                    .unwrap_or(true);
                // The file list is three more calls into libtorrent, so like
                // the peers it is only paid for when a client asks.
                let files = keys
                    .as_ref()
                    .map(|keys| {
                        keys.iter().any(|key| {
                            matches!(key.as_str(), "files" | "file_progress" | "file_priorities")
                        })
                    })
                    .unwrap_or(true);
                let status = self.status_of_with(&id, peers, files, &keys).await?;
                Ok(Value::Dict(filtered(status, &keys)))
            }

            "core.get_torrents_status" => {
                let filter = args.first().cloned();
                let keys = wanted_keys(&args, 1);
                self.all_status(filter, keys).await
            }

            "core.get_session_status" => {
                let wanted: Vec<String> = args
                    .first()
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                self.session_status(wanted).await
            }

            "core.get_filter_tree" => self.filter_tree().await,

            // One poll's worth of answers, from one walk of the library. The
            // three calls it replaces are still there and still answer on
            // their own; this exists because asking for all three is what a
            // client actually does, twice a second, and doing the walk once
            // is most of what that costs.
            // What a feed offers, and which of the configured rules would
            // take each item. Nothing is added: this is the answer to "will
            // this rule do what I think it will", asked before it is left
            // running for a month.
            "redeluge.test_feed" => {
                let url = string_arg(&args, 0, "a feed address")?;
                let named = args.get(1).and_then(Value::as_str).unwrap_or("").to_owned();

                let body = fetch(&url).await?;
                let body = String::from_utf8(body)
                    .map_err(|_| RpcError::invalid_argument("that feed is not UTF-8"))?;

                let settings = {
                    let config = self.config.lock().await;
                    crate::features::rss::Settings::from_config(config.get("rss")).sane()
                };

                let items: Vec<Value> = crate::features::rss::items(&body)
                    .into_iter()
                    .map(|item| {
                        let taken = settings.rule_for(&named, &item.title);
                        Value::Dict(vec![
                            (Value::Str("title".into()), Value::Str(item.title)),
                            (Value::Str("link".into()), Value::Str(item.link)),
                            (
                                Value::Str("rule".into()),
                                Value::Str(taken.map(|rule| rule.name.clone()).unwrap_or_default()),
                            ),
                            (Value::Str("taken".into()), Value::Bool(taken.is_some())),
                            (
                                Value::Str("label".into()),
                                Value::Str(
                                    taken.map(|rule| rule.label.clone()).unwrap_or_default(),
                                ),
                            ),
                        ])
                    })
                    .collect();

                Ok(Value::Dict(vec![(
                    Value::Str("items".into()),
                    Value::List(items),
                )]))
            }

            "redeluge.update_ui" => {
                let keys = wanted_keys(&args, 0);
                let filter = args.get(1).cloned();
                let stats: Vec<String> = args
                    .get(2)
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                self.update_ui(filter, keys, stats).await
            }

            // ------------------------------------------------ the Label plugin
            //
            // Deluge's plugin surface, answered by the feature that replaced
            // it. See PLUGIN_METHODS for why this is here at all.
            "core.get_enabled_plugins" | "core.get_available_plugins" => {
                Ok(Value::List(vec![Value::Str(EMULATED_PLUGIN.to_owned())]))
            }
            "core.enable_plugin" | "core.disable_plugin" => {
                let wanted = string_arg(&args, 0, "a plugin name")?;
                if !wanted.eq_ignore_ascii_case(EMULATED_PLUGIN) {
                    // Truthful rather than silent: there is no plugin system,
                    // so nothing else can ever be turned on.
                    return Ok(Value::Bool(false));
                }
                // Labels are part of the daemon; they cannot be turned off.
                Ok(Value::Bool(method == "core.enable_plugin"))
            }

            "label.get_labels" => {
                let labels = self.labels().await;
                Ok(Value::List(
                    labels.names().into_iter().map(Value::Str).collect(),
                ))
            }
            "label.add" => {
                let id = normalise_label(&string_arg(&args, 0, "a label")?);
                if id.is_empty() {
                    return Err(RpcError::invalid_argument("a label cannot be empty"));
                }
                let mut labels = self.labels().await;
                if !labels.add(&id) {
                    // The plugin raised here. Clients add before every use and
                    // swallow the error, so the outcome is the same either
                    // way; this one says what happened without an exception.
                    return Ok(Value::Bool(false));
                }
                self.store_labels(&labels).await?;
                tracing::info!(label = %id, "label added");
                Ok(Value::Bool(true))
            }
            "label.remove" => {
                let id = normalise_label(&string_arg(&args, 0, "a label")?);
                let mut labels = self.labels().await;
                if !labels.remove(&id) {
                    return Ok(Value::Bool(false));
                }
                self.store_labels(&labels).await?;
                // Torrents keep their label as an option, so removing the
                // label from the register without clearing them would leave
                // torrents in a group that no longer exists.
                let cleared = self.clear_label(&id).await;
                tracing::info!(label = %id, torrents = cleared, "label removed");
                Ok(Value::Bool(true))
            }
            "label.get_options" => {
                let id = normalise_label(&string_arg(&args, 0, "a label")?);
                let labels = self.labels().await;
                let Some(options) = labels.options(&id) else {
                    return Err(RpcError::invalid_argument(format!("no such label: {id}")));
                };
                Ok(json_to_value(
                    &serde_json::to_value(options).unwrap_or(serde_json::Value::Null),
                ))
            }
            "label.set_options" => {
                let id = normalise_label(&string_arg(&args, 0, "a label")?);
                let Some(given) = args.get(1) else {
                    return Err(RpcError::invalid_argument("options are required"));
                };
                let mut labels = self.labels().await;
                if !labels.contains(&id) {
                    return Err(RpcError::invalid_argument(format!("no such label: {id}")));
                }

                // Merged over what is stored, because a client that sets one
                // option sends one option.
                let mut merged =
                    serde_json::to_value(labels.options(&id).cloned().unwrap_or_default())
                        .unwrap_or_else(|_| serde_json::json!({}));
                if let (Some(target), serde_json::Value::Object(changes)) =
                    (merged.as_object_mut(), value_to_json(given))
                {
                    for (key, value) in changes {
                        target.insert(key, value);
                    }
                }
                let options: crate::features::label::Options = serde_json::from_value(merged)
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

                labels.labels.insert(id.clone(), options.clone());
                self.store_labels(&labels).await?;

                // Applied to what already carries the label, which is what the
                // plugin did: the options are the label's, not the torrent's.
                self.apply_label_options(&id, &options).await;
                Ok(Value::None)
            }
            "label.set_torrent" => {
                let torrent_id = string_arg(&args, 0, "a torrent id")?;
                let id = normalise_label(&string_arg(&args, 1, "a label")?);
                self.assign_label(&torrent_id, &id).await?;
                tracing::info!(torrent = %torrent_id, label = %id, by = %context.username,
                    "label set");
                Ok(Value::None)
            }
            // What the daemon did without being asked, newest first. Each rule
            // that acts on its own writes a line here; `activity.rs` says why
            // the log file was not enough.
            // Every place torrents live, local disks and archive targets, with
            // what is free on each. The status bar's free-space button opens it.
            "redeluge.get_storage" => Ok(json_to_value(&self.storage_report().await)),

            // Each archive target as rclone has it set up, secrets left out,
            // and which labels send torrents there. The Archive preferences
            // page shows it.
            "redeluge.get_archive_info" => Ok(json_to_value(&self.archive_info().await)),

            // Everything the archive knows about one torrent, and what rclone
            // says about its files: for the Archive info window.
            "redeluge.get_torrent_archive" => {
                let id = string_arg(&args, 0, "a torrent id")?;
                Ok(json_to_value(&self.torrent_archive(&id).await?))
            }

            "redeluge.get_recent_actions" => {
                let limit = args
                    .first()
                    .and_then(Value::as_i64)
                    .filter(|limit| *limit > 0)
                    .map(|limit| limit as usize)
                    .unwrap_or(crate::activity::CAPACITY);
                let actions = self.manager.activity().recent(limit);
                Ok(Value::List(actions.iter().map(action_value).collect()))
            }

            // What each peer has done, biggest taker first. See `peers.rs`
            // for why a running total cannot come from libtorrent.
            "redeluge.get_peers" => {
                let limit = args
                    .first()
                    .and_then(Value::as_i64)
                    .filter(|limit| *limit > 0)
                    .map(|limit| limit as usize)
                    .unwrap_or(500);
                // Narrows the ledger before the limit, so a search finds a
                // peer that is not one of the biggest takers.
                let query = args
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();

                let rows: Vec<(String, crate::peers::Record)> = {
                    let Ok(ledger) = self.manager.peers().lock() else {
                        return Ok(Value::List(Vec::new()));
                    };
                    ledger
                        .takers(limit, &query)
                        .into_iter()
                        .map(|(address, record)| (address.clone(), record.clone()))
                        .collect()
                };

                // The ledger holds infohashes, because a name can change and a
                // torrent can be removed while the record of what it moved
                // stays true. Names are looked up here, once for the whole
                // answer: a peer seen in a torrent that has since been removed
                // keeps its line and loses only the name.
                let wanted: std::collections::BTreeSet<String> = rows
                    .iter()
                    .flat_map(|(_, record)| record.torrents.iter().cloned())
                    .collect();
                let names = self
                    .manager
                    .with(move |state| {
                        wanted
                            .into_iter()
                            .map(|id| {
                                // `display_name`, the same answer the torrent
                                // list gives. Reading `options.name` alone was
                                // wrong: it is only set for a magnet or a
                                // torrent somebody renamed, so every torrent
                                // added from a file looked like one that had
                                // been removed.
                                let name = state
                                    .torrents
                                    .get(&id)
                                    .map(|torrent| match state.session.torrent_status(&id) {
                                        Ok(status) => torrent.display_name(&status),
                                        Err(_) => torrent.options.name.clone().unwrap_or_default(),
                                    })
                                    .unwrap_or_default();
                                (id, name)
                            })
                            .collect::<BTreeMap<String, String>>()
                    })
                    .await
                    .unwrap_or_default();

                Ok(Value::List(
                    rows.iter()
                        .map(|(address, record)| peer_value(address, record, &names))
                        .collect(),
                ))
            }

            // The clients the `rotate` identity draws from, so the interface
            // can name them and the custom boxes can be filled from one
            // without anybody typing a fingerprint by hand. Static, but the
            // list belongs to the daemon that uses it rather than to a copy in
            // the Web UI that would drift from it.
            "redeluge.get_identity_clients" => Ok(Value::List(
                crate::features::identity::CREDIBLE
                    .iter()
                    .map(|client| {
                        Value::Dict(vec![
                            (
                                Value::Str("name".into()),
                                Value::Str(client.name.to_owned()),
                            ),
                            (
                                Value::Str("user_agent".into()),
                                Value::Str(client.user_agent.to_owned()),
                            ),
                            (
                                Value::Str("peer_id".into()),
                                Value::Str(client.fingerprint.to_owned()),
                            ),
                        ])
                    })
                    .collect(),
            )),

            // What the trackers of one domain are doing, one entry per
            // announce URL under it. `trackerinfo.rs` says why a sidebar row
            // is a domain rather than a tracker, and why this reports what
            // libtorrent already knew instead of scraping for it.
            "redeluge.get_tracker_info" => {
                let host = string_arg(&args, 0, "a tracker host")?;
                let rows = self.tracker_rows().await?;
                let change = self
                    .manager
                    .with({
                        let host = host.clone();
                        move |state| state.tracker_changes.get(&host).cloned()
                    })
                    .await
                    .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
                let mut info = crate::trackerinfo::detail(&rows, &host);
                // When it last went up or down, as the sweep saw it. Absent
                // for a domain that has been neither yet.
                if let (Value::Dict(pairs), Some(change)) = (&mut info, change) {
                    pairs.push((Value::Str("up".into()), Value::Bool(change.up)));
                    pairs.push((Value::Str("since".into()), Value::Float64(change.since)));
                }
                Ok(info)
            }

            // One word per domain: `ok`, `warning`, `down` or `unknown`. The
            // sidebar polls this to colour its tracker rows, so it is the
            // whole answer and nothing per torrent.
            "redeluge.get_tracker_health" => {
                let rows = self.tracker_rows().await?;
                Ok(crate::trackerinfo::health_by_domain(&rows))
            }

            "label.get_config" => {
                let labels = self.labels().await;
                Ok(json_to_value(&labels.to_json()))
            }
            "label.set_config" => {
                let Some(given) = args.first() else {
                    return Err(RpcError::invalid_argument("a dictionary is required"));
                };
                let settings =
                    crate::features::label::Settings::from_config(Some(&value_to_json(given)));
                self.store_labels(&settings).await?;
                Ok(Value::None)
            }

            "core.get_session_state" => {
                let hashes = self
                    .manager
                    .with(|state| state.session.torrent_hashes())
                    .await
                    .unwrap_or_default();
                Ok(Value::List(hashes.into_iter().map(Value::Str).collect()))
            }

            "core.get_external_ip" => {
                let ip = self
                    .manager
                    .with(|state| state.external_ip.clone())
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                Ok(Value::Str(ip))
            }

            "core.get_listen_port" => {
                let port = self
                    .manager
                    .with(|state| state.session.listen_port())
                    .await
                    .unwrap_or(0);
                Ok(Value::Int(i64::from(port)))
            }

            "core.get_libtorrent_version" => {
                Ok(Value::Str(redeluge_libtorrent::libtorrent_version()))
            }

            "core.get_free_space" | "core.get_available_space" => {
                let path = match args.first().and_then(Value::as_str) {
                    Some(path) if !path.is_empty() => path.to_owned(),
                    _ => {
                        let config = self.config.lock().await;
                        config.string("download_location").unwrap_or("/").to_owned()
                    }
                };
                Ok(Value::Int(free_space(&path)))
            }

            "core.get_path_size" => {
                let path = string_arg(&args, 0, "a path")?;
                Ok(Value::Int(path_size(&path)))
            }

            // ------------------------------------------------------- config
            "core.get_config" => {
                let config = self.config.lock().await;
                Ok(json_map_to_value(config.all()))
            }

            "core.get_config_value" => {
                let key = string_arg(&args, 0, "a key")?;
                let config = self.config.lock().await;
                Ok(config.get(&key).map(json_to_value).unwrap_or(Value::None))
            }

            "core.get_config_values" => {
                let keys: Vec<String> = args
                    .first()
                    .and_then(Value::as_list)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let config = self.config.lock().await;
                Ok(Value::Dict(
                    keys.into_iter()
                        .map(|key| {
                            let value = config.get(&key).map(json_to_value).unwrap_or(Value::None);
                            (Value::Str(key), value)
                        })
                        .collect(),
                ))
            }

            "core.set_config" => {
                let Some(Value::Dict(changes)) = args.first() else {
                    return Err(RpcError::invalid_argument("a dictionary is required"));
                };

                let mut applied = Vec::new();
                {
                    let mut config = self.config.lock().await;
                    for (key, value) in changes {
                        let Some(key) = key.as_str() else { continue };
                        let json = value_to_json(value);
                        match config.set(key, json.clone()) {
                            Ok(()) => applied.push((key.to_owned(), value.clone())),
                            Err(err) => {
                                // One bad key must not lose the rest, and the
                                // client should hear which one was refused.
                                tracing::warn!(key, error = %err, "refused a config change");
                            }
                        }
                    }
                    let _ = config.save();
                }

                for (key, value) in applied {
                    self.manager
                        .announce(Event::ConfigValueChanged { key, value });
                }
                self.apply_config().await;
                Ok(Value::None)
            }

            // -------------------------------------------------------- accounts
            "core.get_auth_levels_mappings" => Ok(Value::List(vec![
                Value::Dict(
                    [
                        AuthLevel::None,
                        AuthLevel::ReadOnly,
                        AuthLevel::Normal,
                        AuthLevel::Admin,
                    ]
                    .into_iter()
                    .map(|level| {
                        (
                            Value::Str(level.as_str().to_owned()),
                            Value::Int(level.as_i64()),
                        )
                    })
                    .collect(),
                ),
                Value::Dict(
                    [
                        AuthLevel::None,
                        AuthLevel::ReadOnly,
                        AuthLevel::Normal,
                        AuthLevel::Admin,
                    ]
                    .into_iter()
                    .map(|level| {
                        (
                            Value::Int(level.as_i64()),
                            Value::Str(level.as_str().to_owned()),
                        )
                    })
                    .collect(),
                ),
            ])),

            "core.get_known_accounts" => {
                let auth = self.auth.lock().await;
                Ok(Value::List(
                    auth.accounts()
                        .into_iter()
                        .map(|(name, level)| {
                            Value::Dict(vec![
                                (Value::Str("username".into()), Value::Str(name)),
                                (
                                    Value::Str("authlevel".into()),
                                    Value::Str(level.as_str().to_owned()),
                                ),
                                (
                                    Value::Str("authlevel_int".into()),
                                    Value::Int(level.as_i64()),
                                ),
                            ])
                        })
                        .collect(),
                ))
            }

            "core.create_account" | "core.update_account" => {
                let username = string_arg(&args, 0, "a username")?;
                let password = string_arg(&args, 1, "a password")?;
                let level = args
                    .get(2)
                    .and_then(Value::as_str)
                    .and_then(AuthLevel::from_name)
                    .ok_or_else(|| RpcError::invalid_argument("an auth level is required"))?;

                let mut auth = self.auth.lock().await;
                let outcome = if method == "core.create_account" {
                    auth.create_account(&username, &password, level)
                } else {
                    auth.update_account(&username, &password, level)
                };
                outcome.map_err(|err| RpcError::new("AuthManagerError", err.to_string()))?;
                Ok(Value::Bool(true))
            }

            "core.remove_account" => {
                let username = string_arg(&args, 0, "a username")?;
                if username == context.username {
                    return Err(RpcError::new(
                        "AuthManagerError",
                        "You cannot delete your own account while logged in!",
                    ));
                }
                let mut auth = self.auth.lock().await;
                auth.remove_account(&username)
                    .map_err(|err| RpcError::new("AuthManagerError", err.to_string()))?;
                Ok(Value::Bool(true))
            }

            // ------------------------------------------------------- the rest
            other => {
                // The contract knows this method exists, so the gap is here
                // rather than in the caller. Saying which one is missing is
                // what makes the gap closable.
                tracing::warn!(method = other, "method not implemented yet");
                Err(RpcError::new(
                    "NotImplementedError",
                    format!("{other} is not implemented in this daemon yet"),
                ))
            }
        }
    }
}

/// Fetches a URL, for the two methods that need one.
///
/// Bounded on purpose: an unbounded download from a URL a client chose is a way
/// to fill the daemon's memory from the outside.
pub(crate) async fn fetch(url: &str) -> Result<Vec<u8>, RpcError> {
    const MAX: usize = 16 * 1024 * 1024;

    let response = crate::features::http_client()
        .get(url)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|err| RpcError::new("HTTPError", err.to_string()))?;

    if !response.status().is_success() {
        return Err(RpcError::new(
            "HTTPError",
            format!("{} returned {}", url, response.status()),
        ));
    }
    if let Some(length) = response.content_length() {
        if length as usize > MAX {
            return Err(RpcError::new(
                "HTTPError",
                format!("{url} is larger than {MAX} bytes"),
            ));
        }
    }

    let body = response
        .bytes()
        .await
        .map_err(|err| RpcError::new("HTTPError", err.to_string()))?;
    if body.len() > MAX {
        return Err(RpcError::new(
            "HTTPError",
            format!("{url} is larger than {MAX} bytes"),
        ));
    }
    Ok(body.to_vec())
}

fn filename_from_url(url: &str) -> String {
    url.rsplit('/')
        .next()
        .map(|name| name.split(['?', '#']).next().unwrap_or(name).to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "downloaded.torrent".to_owned())
}

/// Directory entries beginning with a path, for the path chooser.
///
/// Directories only: the chooser is picking somewhere to save, and offering
/// files would be offering something that cannot be chosen.
fn glob_directory(pattern: &str) -> Vec<Value> {
    let path = std::path::Path::new(pattern);
    let (dir, prefix) = if pattern.ends_with('/') {
        (path.to_path_buf(), String::new())
    } else {
        (
            path.parent()
                .unwrap_or(std::path::Path::new("/"))
                .to_path_buf(),
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    };

    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    let mut out: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Hidden directories are not offered, matching the chooser's own
            // default. Someone who wants one can type it.
            if name.starts_with('.') || !name.starts_with(&prefix) {
                return None;
            }
            Some(entry.path().display().to_string())
        })
        .collect();
    out.sort();
    out.into_iter().map(Value::Str).collect()
}

/// Bytes free on the filesystem holding a path.
///
/// Also the disk-space rule's only measurement, which is why it is not private
/// to this file: one reading, one meaning, whether it is answering a client or
/// deciding whether to stop a download.
pub(crate) fn free_space(path: &str) -> i64 {
    disk_space(path).map_or(-1, |(free, _)| free)
}

/// Free and total bytes on the filesystem holding `path`.
pub(crate) fn disk_space(path: &str) -> Option<(i64, i64)> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c_path = CString::new(path).ok()?;
        // SAFETY: statvfs writes into a struct we own and reads a NUL-terminated
        // path we own. Both outlive the call.
        unsafe {
            let mut stat: libc_statvfs = std::mem::zeroed();
            if statvfs(c_path.as_ptr(), &mut stat) != 0 {
                return None;
            }
            let unit = stat.f_frsize as i64;
            Some((
                (stat.f_bavail as i64).saturating_mul(unit),
                (stat.f_blocks as i64).saturating_mul(unit),
            ))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Total size of a file, or of everything under a directory.
/// One directory, listed for something that has to show it to a person.
///
/// `core.get_completion_paths` exists and is not this: it completes a path a
/// person is typing, and it answers with directories only, because that is all
/// a download location can be. Choosing what to make a torrent from is the
/// other case — a single file is a perfectly good torrent — so this answers
/// with both, and says which is which.
///
/// Hidden entries are left out. The builder skips them too, so offering one
/// would be offering a torrent that comes back empty.
///
/// An unreadable directory answers with no entries rather than an error: the
/// daemon runs as its own user and a browser walking a filesystem will meet
/// directories it cannot open. That is a fact about the directory, not a
/// failure of the call.
fn list_directory(path: &str) -> Value {
    let requested = if path.is_empty() { "/" } else { path };
    let mut here = std::path::Path::new(requested).to_path_buf();
    // A file is not a directory to list; the one it sits in is what was meant.
    if here.is_file() {
        if let Some(parent) = here.parent() {
            here = parent.to_path_buf();
        }
    }

    let mut directories: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&here) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            // Following the link, so that a symlinked library reads as the
            // directory it points at rather than as a file of no size.
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            let directory = meta.is_dir();
            let item = Value::Dict(vec![
                (Value::Str("name".into()), Value::Str(name)),
                (
                    Value::Str("path".into()),
                    Value::Str(entry.path().display().to_string()),
                ),
                (
                    Value::Str("kind".into()),
                    Value::Str(if directory { "dir" } else { "file" }.into()),
                ),
                // Only for a file. A directory's size means walking all of it,
                // which is `core.get_path_size` and is asked for one directory
                // at a time rather than for every row of a listing.
                (
                    Value::Str("size".into()),
                    if directory {
                        Value::None
                    } else {
                        Value::Int(meta.len() as i64)
                    },
                ),
            ]);
            if directory {
                directories.push(item);
            } else {
                files.push(item);
            }
        }
    }

    let sort_key = |item: &Value| {
        item.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase()
    };
    directories.sort_by_key(sort_key);
    files.sort_by_key(sort_key);
    directories.append(&mut files);

    Value::Dict(vec![
        (
            Value::Str("path".into()),
            Value::Str(here.display().to_string()),
        ),
        (
            Value::Str("parent".into()),
            match here.parent() {
                Some(parent) => Value::Str(parent.display().to_string()),
                // The root has nowhere above it, and a browser needs to be
                // told that rather than offered a button that does nothing.
                None => Value::None,
            },
        ),
        (Value::Str("entries".into()), Value::List(directories)),
    ])
}

/// How an add refused for a ban begins, which is what lets a watched
/// directory tell it from a failure worth trying again.
const BANNED: &str = "this torrent is banned: ";

pub(crate) fn is_banned_refusal(err: &RpcError) -> bool {
    err.exception == "AddTorrentError" && err.message.starts_with(BANNED)
}

/// One banned torrent, as `redeluge.get_banned` answers it.
fn banned_value(hash: &str, entry: &crate::banned::Entry, present: bool) -> Value {
    let text = |value: &str| Value::Str(value.to_owned());
    Value::Dict(vec![
        (text("id"), text(hash)),
        (text("at"), Value::Float64(entry.at)),
        (text("name"), text(&entry.name)),
        (text("tracker"), text(&entry.tracker)),
        (text("label"), text(&entry.label)),
        (text("reason"), text(&entry.reason)),
        (text("in_session"), Value::Bool(present)),
        (text("arr_state"), text(entry.arr.state.as_str())),
        (text("arr_message"), text(&entry.arr.message)),
        (text("arr_at"), Value::Float64(entry.arr.at)),
    ])
}

/// What came of telling an *arr, in a word and a sentence.
fn arr_outcome_value(outcome: &Result<crate::arr::Outcome, String>) -> Value {
    let (state, message) = match outcome {
        Ok(crate::arr::Outcome::Blocklisted) => ("blocklisted", String::new()),
        Ok(crate::arr::Outcome::NotInQueue) => ("not_in_queue", String::new()),
        Err(err) => ("failed", err.clone()),
    };
    Value::Dict(vec![
        (Value::Str("state".into()), Value::Str(state.into())),
        (Value::Str("message".into()), Value::Str(message)),
    ])
}

pub(crate) fn path_size(path: &str) -> i64 {
    let path = std::path::Path::new(path);
    let Ok(meta) = std::fs::metadata(path) else {
        return -1;
    };
    if meta.is_file() {
        return meta.len() as i64;
    }

    let mut total = 0i64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len() as i64;
            }
        }
    }
    total
}

#[cfg(unix)]
#[repr(C)]
#[allow(non_camel_case_types)]
struct libc_statvfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
    f_spare: [i32; 6],
}

#[cfg(unix)]
extern "C" {
    #[link_name = "statvfs64"]
    fn statvfs(path: *const std::ffi::c_char, buf: *mut libc_statvfs) -> i32;
}

/// Applies the per-torrent limits and flags an added torrent carries.
///
/// libtorrent takes the flags in the add request but not the limits, so
/// without this a torrent added with a speed cap ran uncapped until something
/// set the option a second time.
fn apply_limits(state: &mut crate::manager::SessionState, id: &str, options: &TorrentOptions) {
    let _ = state
        .session
        .set_max_connections(id, options.max_connections as i32);
    let _ = state
        .session
        .set_max_uploads(id, options.max_upload_slots as i32);
    let _ = state
        .session
        .set_download_limit(id, kib_to_bytes(options.max_download_speed));
    let _ = state
        .session
        .set_upload_limit(id, kib_to_bytes(options.max_upload_speed));

    let change = FlagChange::new()
        .set_to(flags::SEQUENTIAL_DOWNLOAD, options.sequential_download)
        .set_to(flags::SUPER_SEEDING, options.super_seeding);
    let _ = state.session.set_flags(id, change);

    if options.prioritize_first_last {
        apply_first_last_priority(state, id, true);
    }
}

/// Raises the priority of the pieces at each end of each file.
///
/// This is what "prioritise first and last pieces" means: a media player can
/// read a file's header and its index before the middle has arrived. The
/// setting was stored and never acted on, by `core.set_torrent_options` as
/// well as on add.
///
/// Only the boundary pieces are touched, and a file the user skipped is left
/// alone: writing a whole priority array would quietly un-skip it.
fn apply_first_last_priority(state: &mut crate::manager::SessionState, id: &str, on: bool) {
    let Ok(status) = state.session.torrent_status(id) else {
        return;
    };
    if status.piece_length <= 0 || status.num_pieces <= 0 {
        // No metadata yet. A magnet gets this applied when the torrent is next
        // given options; there is nothing to prioritise before then.
        return;
    }

    let Ok(files) = state.session.files(id) else {
        return;
    };
    let Ok(priorities) = state.session.file_priorities(id) else {
        return;
    };
    let Ok(mut pieces) = state.session.piece_priorities(id) else {
        return;
    };

    let length = i64::from(status.piece_length);
    let last_piece = pieces.len().saturating_sub(1);

    for file in &files {
        let own = priorities.get(file.index as usize).copied().unwrap_or(4);
        if own == 0 || file.size <= 0 {
            continue;
        }
        let first = (file.offset / length) as usize;
        let last = ((file.offset + file.size - 1) / length) as usize;
        for piece in [first.min(last_piece), last.min(last_piece)] {
            if let Some(slot) = pieces.get_mut(piece) {
                *slot = if on { 7 } else { own };
            }
        }
    }

    let _ = state.session.prioritize_pieces(id, &pieces);
}

/// Keeps the user's own copy of a `.torrent`, if they asked for one.
///
/// `copy_torrent_file` and `torrentfiles_location` are Deluge settings that
/// this daemon stored and never acted on. The copy is named after the file it
/// was added from where there is one, and after the torrent otherwise, which
/// is what a magnet gives you.
fn copy_torrent_file(directory: &str, filename: &str, id: &str, bytes: &[u8]) {
    if directory.is_empty() {
        return;
    }
    let name = if filename.is_empty() {
        format!("{id}.torrent")
    } else {
        // Only the last component, and nothing that climbs out of the
        // directory: the name came from a client.
        let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
        let base = base.trim_matches('.');
        if base.is_empty() {
            format!("{id}.torrent")
        } else {
            base.to_owned()
        }
    };

    let path = std::path::Path::new(directory).join(name);
    if let Err(err) = std::fs::create_dir_all(directory).and_then(|()| std::fs::write(&path, bytes))
    {
        tracing::warn!(torrent = %id, path = %path.display(), error = %err,
            "could not keep a copy of the torrent file");
    }
}

/// The options a torrent is added with: the configured defaults, with
/// whatever the client sent on top.
///
/// `defaults` used to be `TorrentOptions::default()`, a constant, so every
/// preference under "Add Torrent Options", the per-torrent bandwidth limits
/// and the seeding rules were stored and never read. A client that sends a key
/// still wins, which is Deluge's order.
fn options_from(value: Option<&Value>, defaults: TorrentOptions) -> TorrentOptions {
    let mut options = defaults;
    let Some(Value::Dict(entries)) = value else {
        return options;
    };

    for (key, value) in entries {
        let Some(key) = key.as_str() else { continue };
        match key {
            "download_location" | "save_path" => {
                options.save_path = value.as_str().map(str::to_owned)
            }
            "name" => options.name = value.as_str().map(str::to_owned),
            "add_paused" => options.paused = value.as_bool().unwrap_or(false),
            "auto_managed" => options.auto_managed = value.as_bool().unwrap_or(true),
            "sequential_download" => options.sequential_download = value.as_bool().unwrap_or(false),
            "pre_allocate_storage" => {
                options.storage_mode = if value.as_bool().unwrap_or(false) {
                    "allocate".to_owned()
                } else {
                    "sparse".to_owned()
                };
            }
            "prioritize_first_last_pieces" => {
                options.prioritize_first_last = value.as_bool().unwrap_or(false)
            }
            "max_connections" => options.max_connections = value.as_i64().unwrap_or(-1),
            "max_upload_slots" => options.max_upload_slots = value.as_i64().unwrap_or(-1),
            "move_completed" => options.move_completed = value.as_bool().unwrap_or(false),
            "move_completed_path" => {
                options.move_completed_path = value.as_str().map(str::to_owned)
            }
            "label" => options.label = normalise_label(value.as_str().unwrap_or_default()),
            "owner" => options.owner = value.as_str().unwrap_or_default().to_owned(),
            "shared" => options.shared = value.as_bool().unwrap_or(false),
            "super_seeding" => options.super_seeding = value.as_bool().unwrap_or(false),
            "stop_at_ratio" => options.stop_at_ratio = value.as_bool().unwrap_or(false),
            "remove_at_ratio" => options.remove_at_ratio = value.as_bool().unwrap_or(false),
            "file_priorities" => {
                if let Value::List(items) = value {
                    options.file_priorities = items
                        .iter()
                        .filter_map(|item| item.as_i64())
                        .map(|priority| priority.clamp(0, 7) as u8)
                        .collect();
                }
            }
            _ => {}
        }
    }
    options
}

pub(crate) fn json_to_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::None,
        serde_json::Value::Bool(value) => Value::Bool(*value),
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(integer) => Value::Int(integer),
            None => Value::Float64(number.as_f64().unwrap_or(0.0)),
        },
        serde_json::Value::String(text) => Value::Str(text.clone()),
        serde_json::Value::Array(items) => Value::List(items.iter().map(json_to_value).collect()),
        serde_json::Value::Object(map) => json_map_to_value(map),
    }
}

fn json_map_to_value(map: &serde_json::Map<String, serde_json::Value>) -> Value {
    Value::Dict(
        map.iter()
            .map(|(key, value)| (Value::Str(key.clone()), json_to_value(value)))
            .collect(),
    )
}

fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::None => serde_json::Value::Null,
        Value::Bool(value) => serde_json::Value::Bool(*value),
        Value::Int(value) => serde_json::Value::Number((*value).into()),
        Value::BigInt(text) => serde_json::Value::String(text.clone()),
        Value::Float32(value) => serde_json::Number::from_f64(f64::from(*value))
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Float64(value) => serde_json::Number::from_f64(*value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Str(text) => serde_json::Value::String(text.clone()),
        Value::Bytes(raw) => serde_json::Value::String(String::from_utf8_lossy(raw).into_owned()),
        Value::List(items) => serde_json::Value::Array(items.iter().map(value_to_json).collect()),
        Value::Dict(entries) => serde_json::Value::Object(
            entries
                .iter()
                .filter_map(|(key, value)| {
                    key.as_str()
                        .map(|key| (key.to_owned(), value_to_json(value)))
                })
                .collect(),
        ),
    }
}

impl Core {
    /// Adds a magnet, waits for its metadata, then removes it again.
    ///
    /// What the add dialog uses to show the file list before the user commits.
    /// The torrent is added paused so it never starts downloading content, and
    /// it is always removed, including when the wait times out.
    async fn prefetch_metadata(&self, uri: &str, seconds: u64) -> Result<Value, RpcError> {
        let request = AddTorrent::from_magnet(uri.to_owned(), "/tmp".to_owned()).paused(true);
        let id = self
            .manager
            .with(move |state| state.session.add_torrent(&request))
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        let mut metadata = None;

        while std::time::Instant::now() < deadline {
            let wanted = id.clone();
            let ready = self
                .manager
                .with(move |state| {
                    let status = state.session.torrent_status(&wanted).ok()?;
                    status
                        .has_metadata
                        .then(|| state.session.torrent_file(&wanted).ok())
                        .flatten()
                })
                .await
                .ok()
                .flatten();

            if let Some(bytes) = ready {
                metadata = Some(bytes);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }

        // Removed either way: leaving it behind would put a torrent nobody
        // asked for in the session and in the saved state.
        let cleanup = id.clone();
        let _ = self
            .manager
            .with(move |state| {
                let _ = state.session.remove_torrent(&cleanup, false);
            })
            .await;

        Ok(Value::List(vec![
            Value::Str(id),
            metadata.map(Value::Bytes).unwrap_or(Value::None),
        ]))
    }

    /// One torrent's status. `peers` costs a second call into libtorrent and a
    /// country lookup each, so it is only paid for when a client asks.
    async fn status_of_with(
        &self,
        id: &str,
        peers: bool,
        files: bool,
        keys: &Option<Vec<String>>,
    ) -> Result<BTreeMap<String, Value>, RpcError> {
        let grace = self.idle_grace().await;
        let rules = self.tracker_rules().await;
        // A label can forbid the removals a tracker rule schedules, and the
        // countdown this reports has to agree with what will happen.
        let labels = self.labels().await;
        let wanted = id.to_owned();
        let keys = crate::torrent::KeySet::of(keys);
        let status = self
            .manager
            .with(move |state| {
                let torrent = state.torrents.get(&wanted)?.clone();
                let status = state.session.torrent_status(&wanted).ok()?;
                let trackers = state.tracker_list(&status, keys.wants("trackers"));
                let file_list = if files {
                    Some((
                        state.session.files(&wanted).unwrap_or_default(),
                        state.session.file_progress(&wanted).unwrap_or_default(),
                        state.session.file_priorities(&wanted).unwrap_or_default(),
                    ))
                } else {
                    None
                };
                let peers = if peers {
                    state
                        .session
                        .peers(&wanted)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|peer| {
                            let (code, name) = state.country_and_name_of(&peer.ip);
                            let country = crate::torrent::PeerCountry { code, name };
                            (peer, country)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let idle_since = state.idle_since.get(&wanted).copied().unwrap_or_default();
                let protected = labels.never_removes(&torrent.options.label);
                let rule_host =
                    (!torrent.options.xseed_of.is_empty()).then(|| state.rule_host(&status));
                let mut out = torrent.status_with_peers(
                    &status,
                    state.session_paused,
                    &trackers,
                    &peers,
                    idle_since,
                    grace,
                    &rules,
                    &keys,
                    protected,
                    rule_host.as_deref(),
                );
                if let Some((entries, progress, priorities)) = file_list {
                    crate::torrent::put_files(&mut out, &entries, &progress, &priorities);
                }
                Some(out)
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        status.ok_or_else(|| RpcError::new("InvalidTorrentError", format!("no such torrent: {id}")))
    }

    async fn all_status(
        &self,
        filter: Option<Value>,
        keys: Option<Vec<String>>,
    ) -> Result<Value, RpcError> {
        let grace = self.idle_grace().await;
        let rules = self.tracker_rules().await;
        let labels = self.labels().await;
        let wanted_keys = keys_for(&keys, filter.as_ref());
        let all = self
            .manager
            .with(move |state| {
                let statuses = state.session.all_torrent_status();
                status_rows(state, &statuses, grace, &rules, &labels, &wanted_keys)
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        Ok(only_wanted(all, filter.as_ref(), &keys))
    }

    async fn session_status(&self, wanted: Vec<String>) -> Result<Value, RpcError> {
        let (counters, rates) = self
            .manager
            .with(|state| {
                state.session.post_session_stats();
                let statuses = state.session.all_torrent_status();
                (state.counters.clone(), rate_totals(&statuses))
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        Ok(session_status_of(&counters, rates, wanted))
    }

    /// Everything one poll asks for, off one pass of the library.
    ///
    /// The Web UI wants the torrent list, the sidebar's counts and the session
    /// totals, and asked for them as three calls. The daemon answers one call
    /// at a time per connection, so that was three round trips, and each of
    /// the three walked every torrent in the session — the expensive part,
    /// done three times for one refresh. This is the same three answers from
    /// one walk.
    ///
    /// The three keep their own methods: a client that wants only the list
    /// asks for only the list, and every existing client keeps working.
    async fn update_ui(
        &self,
        filter: Option<Value>,
        keys: Option<Vec<String>>,
        stats: Vec<String>,
    ) -> Result<Value, RpcError> {
        let grace = self.idle_grace().await;
        let rules = self.tracker_rules().await;
        let labels = self.labels().await;
        let wanted_keys = keys_for(&keys, filter.as_ref());

        let (rows, filters, counters, rates) = self
            .manager
            .with(move |state| {
                // Asked for before the walk, as `core.get_session_status`
                // does: the alert carrying the counters arrives after this
                // returns, so what goes out now is the previous call's.
                state.session.post_session_stats();
                let statuses = state.session.all_torrent_status();
                let rows = status_rows(state, &statuses, grace, &rules, &labels, &wanted_keys);
                let filters = filter_rows(state, &statuses);
                (
                    rows,
                    filters,
                    state.counters.clone(),
                    rate_totals(&statuses),
                )
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        Ok(Value::Dict(vec![
            (
                Value::Str("torrents".to_owned()),
                only_wanted(rows, filter.as_ref(), &keys),
            ),
            (Value::Str("filters".to_owned()), filter_tree_of(filters)),
            (
                Value::Str("stats".to_owned()),
                session_status_of(&counters, rates, stats),
            ),
        ]))
    }

    /// The counts every client draws its sidebar from.
    async fn filter_tree(&self) -> Result<Value, RpcError> {
        let statuses = self
            .manager
            .with(|state| {
                let statuses = state.session.all_torrent_status();
                filter_rows(state, &statuses)
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;

        Ok(filter_tree_of(statuses))
    }

    // The shaping of that answer is `filter_tree_of`, below: `update_ui`
    // builds the same tree from a walk it has already done.

    /// Removes one torrent, telling every client before and after, as
    /// `core.remove_torrent` does.
    /// Each archive target: its settings, whether it answers, what rclone
    /// says about itself behind it, and the labels that use it.
    /// One torrent as the archive sees it: where it is, what its label asks,
    /// the archive's own flags, and rclone's queue and transfer entries for
    /// its files. Nothing here waits on a mount: rclone answers through its
    /// rc, with a timeout.
    async fn torrent_archive(&self, id: &str) -> Result<serde_json::Value, RpcError> {
        use crate::features::archive;
        use serde_json::json;

        let (targets, labels) = {
            let config = self.config.lock().await;
            (
                archive::Settings::from_config(config.get("archive")).usable(),
                crate::features::label::Settings::from_config(config.get("label")),
            )
        };
        let found = {
            let id = id.to_owned();
            self.manager
                .with(move |state| {
                    let status = state.session.torrent_status(&id).ok()?;
                    let torrent = state.torrents.get(&id)?;
                    Some((
                        status.name.clone(),
                        status.save_path.clone(),
                        torrent.state(&status, state.session_paused).to_string(),
                        torrent.options.label.clone(),
                        torrent.archive_state.map(|archived| archived.as_str()),
                        torrent.archive_target.clone(),
                        torrent.archive_note.clone(),
                        torrent.moving_to.clone(),
                        json!({
                            "held_for_upload": torrent.options.archive_upload_held,
                            "held_while_offline": torrent.options.archive_paused,
                            "resumed_by_hand": torrent.upload_hold_declined,
                            "paused": status.is_paused,
                            "moving": status.moving_storage || torrent.moving_to.is_some(),
                            "finished": status.is_finished,
                            "size": status.total_wanted.max(status.total_done),
                            "since_upload": status.time_since_upload,
                            "since_download": status.time_since_download,
                        }),
                        state.archive_offline.clone(),
                    ))
                })
                .await
                .map_err(|err| RpcError::invalid_argument(err.to_string()))?
        };
        let Some((
            name,
            save_path,
            state,
            label,
            archive_state,
            target_name,
            note,
            moving_to,
            flags,
            offline_paths,
        )) = found
        else {
            return Err(RpcError::new("InvalidTorrentError", "no such torrent"));
        };

        let rule = labels.options(&label).map(|options| {
            json!({
                "archive": options.apply_archive,
                "target": options.archive_target,
                "after_hours": options.archive_after_hours,
                "restore_local": options.restore_local,
            })
        });
        let target = target_name
            .as_deref()
            .and_then(|name| targets.iter().find(|target| target.name == name))
            .or_else(|| archive::target_of(&save_path, &targets));

        let mut rclone = json!({ "rc": "none" });
        if let Some(target) = target.filter(|target| !target.rc_url.is_empty()) {
            let relative = format!(
                "{}/{}",
                save_path
                    .get(target.path.len()..)
                    .unwrap_or("")
                    .trim_matches('/'),
                name
            )
            .trim_start_matches('/')
            .to_owned();
            let client = archive::client();
            match archive::upload_queue(client, &target.rc_url).await {
                Some(queue) => {
                    let mine: Vec<serde_json::Value> = archive::queued_for(&relative, &queue)
                        .into_iter()
                        .map(|item| {
                            json!({
                                "id": item.id,
                                "name": item.name,
                                "tries": item.tries,
                                "uploading": item.uploading,
                                "next_try_in": item.expiry,
                                "failed": item.failed(),
                            })
                        })
                        .collect();
                    let sending: Vec<serde_json::Value> =
                        archive::transfers(client, &target.rc_url)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|entry| {
                                entry
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|file| {
                                        archive::is_syncing(&relative, &[file.to_owned()])
                                    })
                            })
                            .collect();
                    rclone = json!({
                        "rc": "ok",
                        "relative": relative,
                        "queue": mine,
                        "transfers": sending,
                    });
                }
                None => rclone = json!({ "rc": "unreachable" }),
            }
        }

        Ok(json!({
            "name": name,
            "state": state,
            "label": label,
            "location": save_path,
            "moving_to": moving_to,
            "archive_state": archive_state.unwrap_or(""),
            "note": note,
            "target": target.map(|target| json!({
                "name": target.name,
                "path": target.path,
                "rc_url": archive::redact(&target.rc_url),
                "online": !offline_paths.contains(&target.path),
            })),
            "rule": rule,
            "flags": flags,
            "rclone": rclone,
        }))
    }

    async fn archive_info(&self) -> serde_json::Value {
        use crate::features::archive;

        let (targets, labels) = {
            let config = self.config.lock().await;
            (
                archive::Settings::from_config(config.get("archive")).usable(),
                crate::features::label::Settings::from_config(config.get("label")),
            )
        };
        let offline = self
            .manager
            .with(|state| state.archive_offline.clone())
            .await
            .unwrap_or_default();

        let client = archive::client();
        let mut rows = Vec::new();
        for target in targets {
            let online = !offline.contains(&target.path);
            let rclone = match target.rc_url.is_empty() {
                true => serde_json::Value::Object(Default::default()),
                false => archive::describe(client, &target.rc_url).await,
            };
            let rc = match (target.rc_url.is_empty(), rclone.get("version").is_some()) {
                (true, _) => "none",
                (false, true) => "ok",
                (false, false) => "unreachable",
            };
            let used_by: Vec<&String> = labels
                .labels
                .iter()
                .filter(|(_, options)| {
                    options
                        .archive_rule()
                        .is_some_and(|(name, _)| name == target.name)
                })
                .map(|(label, _)| label)
                .collect();
            rows.push(serde_json::json!({
                "name": target.name,
                "path": target.path,
                "rc_url": archive::redact(&target.rc_url),
                "online": online,
                "rc": rc,
                "rclone": rclone,
                "labels": used_by,
            }));
        }
        serde_json::Value::Array(rows)
    }

    /// Every place torrents live and what is free there, for the storage
    /// window: one row per local filesystem, one per archive target.
    ///
    /// Nothing here may hang on a dead mount: an archive the sweep found
    /// offline is not measured at all, and every measurement has a timeout.
    async fn storage_report(&self) -> serde_json::Value {
        use crate::features::archive;
        use serde_json::json;

        let (download, move_completed, targets) = {
            let config = self.config.lock().await;
            (
                config.string("download_location").unwrap_or("/").to_owned(),
                config
                    .boolean("move_completed")
                    .unwrap_or(false)
                    .then(|| config.string("move_completed_path").map(str::to_owned))
                    .flatten(),
                archive::Settings::from_config(config.get("archive")).usable(),
            )
        };

        // Where each torrent is and how big it is, and which targets are down.
        let (torrents, offline) = self
            .manager
            .with(|state| {
                let torrents: Vec<(String, i64)> = state
                    .session
                    .all_torrent_status()
                    .into_iter()
                    .map(|status| (status.save_path, status.total_wanted.max(status.total_done)))
                    .collect();
                (torrents, state.archive_offline.clone())
            })
            .await
            .unwrap_or_default();

        async fn measure(path: String) -> Option<(i64, i64, u64)> {
            let task = tokio::task::spawn_blocking(move || {
                use std::os::unix::fs::MetadataExt;
                let (free, total) = disk_space(&path)?;
                let device = std::fs::metadata(&path).ok()?.dev();
                Some((free, total, device))
            });
            tokio::time::timeout(archive::PROBE_TIMEOUT, task)
                .await
                .ok()?
                .ok()?
        }

        // Local: the download folder, the completed folder, and every save
        // path not on a target, folded together by filesystem.
        // Torrents per save path, counted once: a library can have thousands
        // of torrents and, with an *arr per-item folder, nearly as many paths.
        let mut per_path: std::collections::BTreeMap<&str, (i64, i64)> =
            std::collections::BTreeMap::new();
        for (path, size) in &torrents {
            let entry = per_path.entry(path.as_str()).or_default();
            entry.0 += 1;
            entry.1 += size;
        }
        let mut local_paths: Vec<String> = vec![download];
        local_paths.extend(move_completed);
        for path in per_path.keys() {
            if archive::target_of(path, &targets).is_none()
                && !local_paths.iter().any(|p| p == path)
            {
                local_paths.push((*path).to_owned());
            }
        }
        // Device -> (paths, free, total, torrents, bytes), in first-seen order.
        let mut locals: Vec<(u64, Vec<String>, i64, i64, i64, i64)> = Vec::new();
        for path in local_paths {
            let Some((free, total, device)) = measure(path.clone()).await else {
                locals.push((u64::MAX, vec![path], -1, -1, 0, 0));
                continue;
            };
            let (count, bytes) = per_path.get(path.as_str()).copied().unwrap_or_default();
            match locals.iter_mut().find(|row| row.0 == device) {
                Some(row) => {
                    row.1.push(path);
                    row.4 += count;
                    row.5 += bytes;
                }
                None => locals.push((device, vec![path], free, total, count, bytes)),
            }
        }

        let mut rows: Vec<serde_json::Value> = locals
            .into_iter()
            .map(|(_, paths, free, total, count, bytes)| {
                json!({
                    "kind": "local",
                    "name": paths[0],
                    "path": paths[0],
                    "paths": paths,
                    "online": free >= 0,
                    "free": free,
                    "total": total,
                    "torrents": count,
                    "torrent_bytes": bytes,
                    "cache_used": -1,
                    "uploads_pending": -1,
                })
            })
            .collect();

        let client = archive::client();
        for target in &targets {
            let online = !offline.contains(&target.path);
            let (free, total) = match online {
                true => measure(target.path.clone())
                    .await
                    .map_or((-1, -1), |(free, total, _)| (free, total)),
                false => (-1, -1),
            };
            let (cache_used, pending) = match online && !target.rc_url.is_empty() {
                true => archive::cache_stats(client, &target.rc_url)
                    .await
                    .unwrap_or((-1, -1)),
                false => (-1, -1),
            };
            let (count, bytes) = per_path
                .iter()
                .filter(|(at, _)| archive::is_under(at, &target.path))
                .fold((0, 0), |(count, bytes), (_, (n, size))| {
                    (count + n, bytes + size)
                });
            rows.push(json!({
                "kind": "archive",
                "name": target.name,
                "path": target.path,
                "paths": [target.path],
                "online": online,
                "free": free,
                "total": total,
                "torrents": count,
                "torrent_bytes": bytes,
                "cache_used": cache_used,
                "uploads_pending": pending,
            }));
        }
        serde_json::Value::Array(rows)
    }

    pub(crate) async fn remove_one(&self, id: &str, with_data: bool) -> Result<(), RpcError> {
        let blocked = {
            let id = id.to_owned();
            self.manager
                .with(move |state| state.removal_blocked(&id, with_data))
                .await
                .unwrap_or(false)
        };
        if blocked {
            return Err(RpcError::new(
                "InvalidTorrentError",
                "its files are on an archive that is offline: remove it once the archive is back, or keep the files",
            ));
        }
        self.manager.announce(Event::PreTorrentRemoved {
            torrent_id: id.to_owned(),
        });
        let removed = {
            let id = id.to_owned();
            self.manager
                .with(move |state| {
                    // Files another torrent still seeds are not this one's
                    // to delete: the last of them to go takes them.
                    let shared = with_data && !state.sharing_files(&id).is_empty();
                    if shared {
                        tracing::info!(torrent = %id, "keeping the files: another torrent seeds them too");
                    }
                    let outcome = state.session.remove_torrent(&id, with_data && !shared);
                    // Forgotten only once libtorrent has let go of it.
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
                tracing::info!(torrent = %id, with_data, "torrent removed");
                self.manager.announce(Event::TorrentRemoved {
                    torrent_id: id.to_owned(),
                });
                Ok(())
            }
            Ok(Err(err)) => {
                tracing::warn!(torrent = %id, with_data, error = %err, "could not remove a torrent");
                Err(RpcError::new("InvalidTorrentError", err.to_string()))
            }
            Err(err) => Err(RpcError::invalid_argument(err.to_string())),
        }
    }

    /// Tells the *arr of a banned torrent's label to blocklist it, and
    /// records the answer on the entry. `automatic` keeps an entry the
    /// instance has not seen yet waiting for another try.
    pub(crate) async fn tell_arr(
        &self,
        hash: &str,
        automatic: bool,
    ) -> Result<crate::arr::Outcome, String> {
        let target = self
            .manager
            .with({
                let hash = hash.to_owned();
                move |state| {
                    let entry = state.banned.torrents.get(&hash)?;
                    Some((entry.label.clone(), state.arr.target(&entry.label).cloned()))
                }
            })
            .await
            .map_err(|err| err.to_string())?;
        let outcome = match target {
            None => Err("this torrent is not on the banned list".to_owned()),
            Some((label, None)) => Err(if label.is_empty() {
                "it has no label, so no *arr to tell".to_owned()
            } else {
                format!("no *arr is set up for the label {label}")
            }),
            Some((_, Some(target))) => {
                crate::arr::blocklist(crate::features::http_client(), &target, hash).await
            }
        };

        let at = crate::features::now();
        let name = self
            .manager
            .with({
                let hash = hash.to_owned();
                let outcome = outcome.clone();
                move |state| {
                    crate::banned::record_arr(state, &hash, &outcome, automatic, at);
                    state
                        .banned
                        .torrents
                        .get(&hash)
                        .map(|entry| (entry.name.clone(), entry.label.clone()))
                        .unwrap_or_default()
                }
            })
            .await
            .unwrap_or_default();
        match &outcome {
            Ok(crate::arr::Outcome::Blocklisted) => {
                tracing::info!(torrent = %hash, label = %name.1, "blocklisted in the *arr");
                self.manager.activity().record(
                    crate::activity::Action::new(
                        crate::activity::rule::BLOCKLIST,
                        crate::activity::did::REPORTED,
                        at,
                    )
                    .torrent(hash, &name.0)
                    .detail(format!(
                        "the *arr of {} blocklisted it and will look for another",
                        name.1
                    )),
                );
            }
            Ok(crate::arr::Outcome::NotInQueue) => {
                tracing::debug!(torrent = %hash, "not in the *arr's queue")
            }
            Err(err) => tracing::warn!(torrent = %hash, error = %err, "could not tell the *arr"),
        }
        outcome
    }

    /// Every torrent, reduced to what a tracker is judged by.
    ///
    /// One pass under the session lock for both tracker questions: the health
    /// of every domain, and the detail of one. Building it twice would mean
    /// taking the lock twice for the same walk.
    pub(crate) async fn tracker_rows(&self) -> Result<Vec<crate::trackerinfo::Row>, RpcError> {
        self.manager
            .with(|state| {
                let session_paused = state.session_paused;
                state
                    .session
                    .all_torrent_status()
                    .into_iter()
                    .filter_map(|status| {
                        let torrent = state.torrents.get(&status.info_hash)?;
                        // The whole list as well as the announced one, because
                        // the fallback to the first tracker is what the status
                        // and the sidebar both use.
                        let trackers = state
                            .session
                            .trackers(&status.info_hash)
                            .unwrap_or_default();
                        Some(crate::trackerinfo::Row {
                            state: torrent.state(&status, session_paused),
                            current: crate::torrent::current_tracker(
                                &status.current_tracker,
                                &trackers,
                            ),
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
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))
    }

    pub(crate) async fn apply_torrent_options(
        &self,
        ids: Vec<String>,
        options: Value,
    ) -> Result<Value, RpcError> {
        let Value::Dict(entries) = options else {
            return Err(RpcError::invalid_argument("a dictionary is required"));
        };

        self.manager
            .with(move |state| {
                for id in &ids {
                    let Some(torrent) = state.torrents.get_mut(id) else {
                        continue;
                    };
                    let mut change = FlagChange::new();
                    let mut first_last = None;

                    for (key, value) in &entries {
                        let Some(key) = key.as_str() else { continue };
                        match key {
                            "max_connections" => {
                                let limit = value.as_i64().unwrap_or(-1);
                                torrent.options.max_connections = limit;
                                let _ = state.session.set_max_connections(id, limit as i32);
                            }
                            "max_upload_slots" => {
                                let limit = value.as_i64().unwrap_or(-1);
                                torrent.options.max_upload_slots = limit;
                                let _ = state.session.set_max_uploads(id, limit as i32);
                            }
                            "max_download_speed" => {
                                let limit = as_f64(value).unwrap_or(-1.0);
                                torrent.options.max_download_speed = limit;
                                let _ = state.session.set_download_limit(id, kib_to_bytes(limit));
                            }
                            "max_upload_speed" => {
                                let limit = as_f64(value).unwrap_or(-1.0);
                                torrent.options.max_upload_speed = limit;
                                let _ = state.session.set_upload_limit(id, kib_to_bytes(limit));
                            }
                            "sequential_download" => {
                                let on = value.as_bool().unwrap_or(false);
                                torrent.options.sequential_download = on;
                                change = change.set_to(flags::SEQUENTIAL_DOWNLOAD, on);
                            }
                            "super_seeding" => {
                                let on = value.as_bool().unwrap_or(false);
                                torrent.options.super_seeding = on;
                                change = change.set_to(flags::SUPER_SEEDING, on);
                            }
                            "auto_managed" => {
                                let on = value.as_bool().unwrap_or(true);
                                torrent.options.auto_managed = on;
                                change = change.set_to(flags::AUTO_MANAGED, on);
                            }
                            "file_priorities" => {
                                if let Value::List(items) = value {
                                    let priorities: Vec<u8> = items
                                        .iter()
                                        .filter_map(|item| item.as_i64())
                                        .map(|p| p.clamp(0, 7) as u8)
                                        .collect();
                                    torrent.options.file_priorities = priorities.clone();
                                    let _ = state.session.prioritize_files(id, &priorities);
                                }
                            }
                            "stop_at_ratio" => {
                                torrent.options.stop_at_ratio = value.as_bool().unwrap_or(false)
                            }
                            "stop_ratio" => {
                                torrent.options.stop_ratio = as_f64(value).unwrap_or(2.0)
                            }
                            "remove_at_ratio" => {
                                torrent.options.remove_at_ratio = value.as_bool().unwrap_or(false)
                            }
                            "move_completed" => {
                                torrent.options.move_completed = value.as_bool().unwrap_or(false)
                            }
                            "move_completed_path" => {
                                torrent.options.move_completed_path =
                                    value.as_str().map(str::to_owned)
                            }
                            "label" => {
                                torrent.options.label =
                                    normalise_label(value.as_str().unwrap_or_default())
                            }
                            "owner" => {
                                torrent.options.owner =
                                    value.as_str().unwrap_or_default().to_owned()
                            }
                            "prioritize_first_last_pieces" => {
                                let on = value.as_bool().unwrap_or(false);
                                torrent.options.prioritize_first_last = on;
                                // Applied after this loop: it reads the whole
                                // session, and the torrent is borrowed here.
                                first_last = Some(on);
                            }
                            "shared" => torrent.options.shared = value.as_bool().unwrap_or(false),
                            "name" => torrent.options.name = value.as_str().map(str::to_owned),
                            _ => {}
                        }
                    }

                    if !change.is_empty() {
                        let _ = state.session.set_flags(id, change);
                    }
                    if let Some(on) = first_last {
                        apply_first_last_priority(state, id, on);
                    }
                }
                state.mark_dirty();
            })
            .await
            .map_err(|err| RpcError::invalid_argument(err.to_string()))?;
        Ok(Value::None)
    }
}

/// One row per torrent, as the sidebar counts them.
type FilterRow = (
    TorrentState,
    String,
    String,
    String,
    bool,
    String,
    bool,
    Option<crate::features::archive::ArchiveState>,
);

/// The sidebar's rows, read off a walk the caller already did.
fn filter_rows(
    state: &mut crate::manager::SessionState,
    statuses: &[redeluge_libtorrent::TorrentStatus],
) -> Vec<FilterRow> {
    let session_paused = state.session_paused;
    statuses
        .iter()
        .filter_map(|status| {
            if !state.torrents.contains_key(&status.info_hash) {
                return None;
            }
            // The fallback to the first tracker is why the list is wanted at
            // all: the sidebar groups by the announced one and the status
            // applies the same rule, so it is fetched only when there is
            // nothing announced to fall back from. Before the torrent is
            // borrowed, because looking it up may fill the cache.
            let trackers = state.tracker_list(status, false);
            let torrent = state.torrents.get(&status.info_hash)?;
            Some((
                torrent.state(status, session_paused),
                crate::torrent::current_tracker(&status.current_tracker, &trackers),
                torrent.options.owner.clone(),
                torrent.options.label.clone(),
                status.download_payload_rate > 0 || status.upload_payload_rate > 0,
                torrent.tracker_status.clone(),
                // The tracker answered and said nobody has this. `-1` is "it
                // has not said", which is why this is not written as `<= 0`.
                !status.is_finished && status.num_complete == 0 && status.num_incomplete == 0,
                torrent.archive_state,
            ))
        })
        .collect()
}

/// One status dictionary per torrent, read off a walk the caller already did.
fn status_rows(
    state: &mut crate::manager::SessionState,
    statuses: &[redeluge_libtorrent::TorrentStatus],
    grace: u64,
    rules: &crate::features::tracker::Settings,
    labels: &crate::features::label::Settings,
    keys: &crate::torrent::KeySet,
) -> Vec<(String, BTreeMap<String, Value>)> {
    let session_paused = state.session_paused;
    let mut out: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
    for status in statuses {
        if !state.torrents.contains_key(&status.info_hash) {
            continue;
        }
        // Before the torrent is borrowed: looking the trackers up may fill
        // the cache that makes the next pass cheap.
        let trackers = state.tracker_list(status, keys.wants("trackers"));
        let xseed = state
            .torrents
            .get(&status.info_hash)
            .is_some_and(|torrent| !torrent.options.xseed_of.is_empty());
        let rule_host = xseed.then(|| state.rule_host(status));
        let idle_since = state
            .idle_since
            .get(&status.info_hash)
            .copied()
            .unwrap_or_default();
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        let protected = labels.never_removes(&torrent.options.label);
        out.push((
            status.info_hash.clone(),
            torrent.status_with_peers(
                status,
                session_paused,
                &trackers,
                &[],
                idle_since,
                grace,
                rules,
                keys,
                protected,
                rule_host.as_deref(),
            ),
        ));
    }
    out
}

/// The rows a client's filter leaves, as the dictionary it expects.
fn only_wanted(
    rows: Vec<(String, BTreeMap<String, Value>)>,
    filter: Option<&Value>,
    keys: &Option<Vec<String>>,
) -> Value {
    let wanted = filter_pairs(filter);
    Value::Dict(
        rows.into_iter()
            .filter(|(_, status)| matches_filter(status, &wanted))
            .map(|(id, status)| (Value::Str(id), Value::Dict(filtered(status, keys))))
            .collect(),
    )
}

/// What every client reads as the session's speed: the sum over torrents.
fn rate_totals(statuses: &[redeluge_libtorrent::TorrentStatus]) -> (i64, i64) {
    let mut download = 0i64;
    let mut upload = 0i64;
    for status in statuses {
        download += i64::from(status.download_payload_rate);
        upload += i64::from(status.upload_payload_rate);
    }
    (download, upload)
}

/// The session's counters, in the shape every client reads.
fn session_status_of(counters: &[i64], rates: (i64, i64), wanted: Vec<String>) -> Value {
    // The names arrive placed at the index their value sits at, so the
    // position in this list is the position in the counters. A name can be
    // empty where the numbering has a gap, and an empty key is not a stat.
    let names = redeluge_libtorrent::Session::stat_names();
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for (index, name) in names.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        let value = counters.get(index).copied().unwrap_or(0);
        out.insert(name.clone(), Value::Int(value));
    }

    // These two are the sum over torrents rather than a counter, and every
    // client reads them.
    out.insert("payload_download_rate".into(), Value::Int(rates.0));
    out.insert("payload_upload_rate".into(), Value::Int(rates.1));
    out.entry("download_rate".into())
        .or_insert(Value::Int(rates.0));
    out.entry("upload_rate".into())
        .or_insert(Value::Int(rates.1));

    let entries: Vec<(Value, Value)> = if wanted.is_empty() {
        out.into_iter()
            .map(|(key, value)| (Value::Str(key), value))
            .collect()
    } else {
        wanted
            .into_iter()
            .map(|key| {
                let value = out.get(&key).cloned().unwrap_or(Value::Int(0));
                (Value::Str(key), value)
            })
            .collect()
    };
    Value::Dict(entries)
}

/// The sidebar's tree, from the rows [`filter_rows`] gathered.
fn filter_tree_of(statuses: Vec<FilterRow>) -> Value {
    let total = statuses.len() as i64;
    let mut by_state: BTreeMap<TorrentState, i64> = BTreeMap::new();
    let mut by_tracker: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_owner: BTreeMap<String, i64> = BTreeMap::new();
    let mut by_label: BTreeMap<String, i64> = BTreeMap::new();
    let mut active = 0i64;
    let mut unregistered = 0i64;
    let mut dead = 0i64;
    let mut archiving = 0i64;
    let mut ar_seeding = 0i64;

    for (state, tracker, owner, label, transferring, tracker_status, dead_swarm, archive) in
        statuses
    {
        *by_state.entry(state).or_insert(0) += 1;
        match archive {
            Some(
                crate::features::archive::ArchiveState::Archiving
                | crate::features::archive::ArchiveState::Syncing,
            ) => archiving += 1,
            Some(crate::features::archive::ArchiveState::Archived)
                if state == TorrentState::Seeding =>
            {
                ar_seeding += 1
            }
            _ => {}
        }
        // Active means moving bytes, not "not paused". A seeding torrent
        // nobody is downloading from is idle, and counting it here put
        // every finished torrent in a category meant for the ones worth
        // watching. This is Deluge's own rule, and the filter below uses
        // the same one, so the count and the list agree.
        if transferring {
            active += 1;
        }
        // The same function the status uses, and that is the whole point.
        // There were two, and they disagreed: this one kept the subdomain
        // and the status dropped it, so the sidebar listed
        // `tracker.example.com` while every torrent was recorded under
        // `example.com`, and clicking the row filtered to nothing. A
        // filter value has to be the value it is compared against.
        // The ones the tracker has stopped recognising. Counted here so
        // the sidebar can offer them as a group: they are otherwise
        // indistinguishable from a torrent that merely has no peers today,
        // and they are the ones that are safe to throw away.
        if crate::torrent::tracker_says_unregistered(&tracker_status) {
            unregistered += 1;
        }
        if dead_swarm {
            dead += 1;
        }
        let host = crate::torrent::tracker_host(&tracker);
        *by_tracker.entry(host).or_insert(0) += 1;
        *by_owner.entry(owner).or_insert(0) += 1;
        *by_label.entry(label).or_insert(0) += 1;
    }

    let pair = |label: &str, count: i64| {
        Value::List(vec![Value::Str(label.to_owned()), Value::Int(count)])
    };

    // `Unregistered` and `Dead` are questions rather than states libtorrent
    // has, exactly as `Active` is a question about right now. The first is
    // the tracker refusing to know the torrent; the second is the tracker
    // answering that nobody has it. They are different problems with
    // different answers, which is why they are different rows.
    // Both sit at the top of the list with the states because that is
    // where somebody looks for them, and `matches_filter` answers both
    // specially so that the row and the list it opens agree.
    let mut states = vec![
        pair("All", total),
        pair("Active", active),
        pair("Unregistered", unregistered),
        pair("Dead", dead),
    ];
    for state in TorrentState::ALL {
        states.push(pair(
            state.as_str(),
            by_state.get(&state).copied().unwrap_or(0),
        ));
        // Archive rows sit under Seeding: (Ar)Seeding is the part of it that
        // seeds off an archive, Archiving what is on its way there. The
        // `state` key itself stays Seeding for the *arr clients.
        if state == TorrentState::Seeding {
            states.push(pair(AR_SEEDING, ar_seeding));
            states.push(pair(ARCHIVING, archiving));
        }
    }

    let mut trackers = vec![pair("All", total)];
    trackers.extend(
        by_tracker
            .into_iter()
            .map(|(host, count)| pair(&host, count)),
    );

    let owners: Vec<Value> = by_owner
        .into_iter()
        .map(|(owner, count)| pair(&owner, count))
        .collect();

    // The Label plugin contributed this category in Deluge, which is why
    // clients already know how to draw it. An unlabelled torrent counts
    // under the empty string, the same key it filters on.
    let mut labels = vec![pair("All", total)];
    labels.extend(by_label.into_iter().map(|(name, count)| pair(&name, count)));

    Value::Dict(vec![
        (Value::Str("state".into()), Value::List(states)),
        (Value::Str("tracker_host".into()), Value::List(trackers)),
        (Value::Str("owner".into()), Value::List(owners)),
        (Value::Str("label".into()), Value::List(labels)),
    ])
}

/// One recorded action, as a client reads it.
fn action_value(action: &crate::activity::Action) -> Value {
    Value::Dict(vec![
        (Value::Str("time".into()), Value::Float64(action.at)),
        (
            Value::Str("rule".into()),
            Value::Str(action.rule.to_owned()),
        ),
        (Value::Str("did".into()), Value::Str(action.did.to_owned())),
        (
            Value::Str("torrent_id".into()),
            Value::Str(action.torrent_id.clone()),
        ),
        (Value::Str("name".into()), Value::Str(action.name.clone())),
        (
            Value::Str("detail".into()),
            Value::Str(action.detail.clone()),
        ),
    ])
}

/// One peer's account, as a client reads it.
///
/// The ratio is left to the caller: a peer that has taken nothing has no
/// ratio, and a zero sent here would invite a division that answers infinity.
fn peer_value(
    address: &str,
    record: &crate::peers::Record,
    names: &BTreeMap<String, String>,
) -> Value {
    // Which of this peer's torrents are one of ours that it also carries
    // elsewhere: the torrents of a content it holds on more than one of ours.
    let crossed: std::collections::BTreeSet<&String> = record
        .contents
        .values()
        .filter(|torrents| torrents.len() > 1)
        .flatten()
        .collect();

    let torrents: Vec<Value> = record
        .torrents
        .iter()
        .map(|id| {
            Value::Dict(vec![
                (Value::Str("hash".into()), Value::Str(id.clone())),
                (
                    Value::Str("name".into()),
                    Value::Str(names.get(id).cloned().unwrap_or_default()),
                ),
                (
                    Value::Str("cross_seed".into()),
                    Value::Bool(crossed.contains(id)),
                ),
            ])
        })
        .collect();

    Value::Dict(vec![
        (Value::Str("address".into()), Value::Str(address.to_owned())),
        (
            Value::Str("client".into()),
            Value::Str(record.client.clone()),
        ),
        (Value::Str("sent".into()), Value::Int(record.sent)),
        (Value::Str("received".into()), Value::Int(record.received)),
        (
            Value::Str("first_seen".into()),
            Value::Float64(record.first_seen),
        ),
        (
            Value::Str("last_seen".into()),
            Value::Float64(record.last_seen),
        ),
        // The torrents themselves, not just how many: "three" is a fact
        // nobody can act on, and the interface is a click away from wanting
        // to know which three.
        (Value::Str("torrents".into()), Value::List(torrents)),
        (
            Value::Str("cross_seeds".into()),
            Value::Int(record.cross_seeds() as i64),
        ),
    ])
}

/// A label as the Label plugin would have stored it.
///
/// Lower case, and only the characters its own validator allowed. Deluge
/// refused anything else outright; refusing here would mean a torrent silently
/// keeping its old label because one character was wrong, so the value is
/// cleaned instead and what survives is what a client sees back.
pub fn normalise_label(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect()
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Int(number) => Some(*number as f64),
        Value::Float32(number) => Some(f64::from(*number)),
        Value::Float64(number) => Some(*number),
        _ => None,
    }
}

/// Deluge's speed settings are in KiB/s and libtorrent's in bytes per second.
fn kib_to_bytes(kib: f64) -> i32 {
    if kib < 0.0 {
        return -1;
    }
    (kib * 1024.0).min(f64::from(i32::MAX)) as i32
}

/// The filter a client sent, as key/value pairs.
fn filter_pairs(filter: Option<&Value>) -> Vec<(String, Vec<String>)> {
    let Some(Value::Dict(entries)) = filter else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|(key, value)| {
            let key = key.as_str()?.to_owned();
            let values = match value {
                Value::List(items) => items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
                other => vec![other.as_str()?.to_owned()],
            };
            Some((key, values))
        })
        .collect()
}

/// Whether the tracker has said, in so many words, that nobody has this.
///
/// Both figures come from an announce the tracker answered: `-1` means it has
/// not said, zero means it said none. A torrent that is finished is excluded
/// because a swarm of nobody is what a finished private torrent looks like on
/// a quiet day, and it is not a problem to be solved.
fn is_dead_swarm(status: &BTreeMap<String, Value>) -> bool {
    let number = |name: &str| status.get(name).and_then(Value::as_i64).unwrap_or(-1);
    let finished = status
        .get("is_finished")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    !finished && number("total_seeds") == 0 && number("total_peers") == 0
}

/// The status fields the quick search looks in.
const SEARCHED: &[&str] = &[
    "name",
    "state",
    "tracker_host",
    "tracker",
    "tracker_status",
    "label",
    "hash",
];

/// The fields a `state` filter reads beyond `state` itself: `Active`,
/// `Unregistered` and `Dead` are questions about the rates, the tracker's last
/// word and the swarm.
const STATE_NEEDS: &[&str] = &[
    "download_payload_rate",
    "upload_payload_rate",
    "tracker_status",
    "total_seeds",
    "total_peers",
    "is_finished",
    "archive_state",
];

/// Sidebar rows answered from `archive_state` rather than `state`.
const AR_SEEDING: &str = "(Ar)Seeding";
const ARCHIVING: &str = "Archiving";

/// The keys to build, which is what the client asked for plus what the filter
/// needs to answer.
///
/// A status is built to the client's key list, and the filter runs against
/// that same status: a key nobody asked to see is missing, and
/// `matches_filter` reads a missing key as "does not match". The grid asks for
/// the columns it draws, so filtering by a tracker with the Tracker column
/// hidden matched nothing at all. The extra keys are built, filtered on, and
/// then dropped by `filtered`, so the answer is the shape the client asked
/// for.
fn keys_for(keys: &Option<Vec<String>>, filter: Option<&Value>) -> crate::torrent::KeySet {
    let Some(named) = keys else {
        return crate::torrent::KeySet::all();
    };
    let mut named = named.clone();
    for (key, _) in filter_pairs(filter) {
        match key.as_str() {
            "keyword" => named.extend(SEARCHED.iter().map(|key| (*key).to_owned())),
            "state" => {
                named.push(key);
                named.extend(STATE_NEEDS.iter().map(|key| (*key).to_owned()));
            }
            _ => named.push(key),
        }
    }
    crate::torrent::KeySet::of(&Some(named))
}

fn matches_filter(status: &BTreeMap<String, Value>, filter: &[(String, Vec<String>)]) -> bool {
    filter.iter().all(|(key, wanted)| {
        // "All" is how every client spells "no filter on this field".
        if wanted.iter().any(|value| value == "All") {
            return true;
        }
        // "Active" is not a state, it is a question about right now: is this
        // torrent moving any bytes? A seeding torrent with no peers is not,
        // however finished it is. Deluge asks it this way too.
        if key == "state" && wanted.iter().any(|value| value == "Active") {
            let rate = |name: &str| status.get(name).and_then(Value::as_i64).unwrap_or_default();
            return rate("download_payload_rate") > 0 || rate("upload_payload_rate") > 0;
        }
        // Nor is "Unregistered": it is what the tracker last said about the
        // torrent, not what the torrent is doing. A private tracker that has
        // pruned one answers every announce the same way for ever, and this is
        // how those are gathered up to be thrown away.
        if key == "state" && wanted.iter().any(|value| value == "Unregistered") {
            return status
                .get("tracker_status")
                .and_then(Value::as_str)
                .is_some_and(crate::torrent::tracker_says_unregistered);
        }
        // Nor is "Dead", which is a question about the swarm: the tracker
        // answered, and what it answered was that nobody has this any more.
        // Distinct from `Unregistered`, where the tracker still has a record
        // and refuses it, and from a torrent nothing is arriving for, which
        // may be the connection rather than the content. `-1` is libtorrent
        // for "the tracker has not said", which is not the same as zero and is
        // why this cannot be written as `<= 0`.
        if key == "state" && wanted.iter().any(|value| value == "Dead") {
            return is_dead_swarm(status);
        }
        if key == "state"
            && wanted
                .iter()
                .any(|value| value == AR_SEEDING || value == ARCHIVING)
        {
            let field = |name: &str| status.get(name).and_then(Value::as_str).unwrap_or_default();
            return if wanted.iter().any(|value| value == AR_SEEDING) {
                field("archive_state") == "archived" && field("state") == "Seeding"
            } else {
                matches!(field("archive_state"), "archiving" | "syncing")
            };
        }
        // The quick search. Deluge looks in more than the name, so that
        // "error" or the name of a tracker finds what you meant, and every
        // term has to match.
        if key == "keyword" {
            return wanted
                .iter()
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|term| !term.is_empty())
                .all(|term| matches_keyword(status, &term.to_lowercase()));
        }
        // `name` is the other free-text filter, and it is a substring rather
        // than an exact match: nothing would ever match a whole torrent name
        // typed by hand.
        if key == "name" {
            let Some(name) = status.get("name").and_then(Value::as_str) else {
                return false;
            };
            let name = name.to_lowercase();
            return wanted
                .iter()
                .any(|value| name.contains(&value.to_lowercase()));
        }
        match status.get(key).and_then(Value::as_str) {
            Some(actual) => wanted.iter().any(|value| value == actual),
            None => false,
        }
    })
}

/// One search term against the fields Deluge searched.
///
/// Name, state, tracker, tracker message, label and the infohash. The file
/// list is the one field upstream searched that this does not: it is not in
/// the status, and fetching every torrent's files to answer a keystroke would
/// be a great deal of work for a search box.
fn matches_keyword(status: &BTreeMap<String, Value>, term: &str) -> bool {
    SEARCHED.iter().any(|key| {
        status
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.to_lowercase().contains(term))
    })
}

#[cfg(test)]
mod key_tests {
    use super::*;

    fn status() -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        out.insert("name".to_owned(), Value::Str("a torrent".to_owned()));
        out.insert("state".to_owned(), Value::Str("Seeding".to_owned()));
        out.insert("progress".to_owned(), Value::Float64(100.0));
        out
    }

    fn named(keys: &[&str]) -> Option<Vec<String>> {
        Some(keys.iter().map(|key| (*key).to_owned()).collect())
    }

    #[test]
    fn naming_no_keys_answers_with_all_of_them() {
        assert_eq!(filtered(status(), &None).len(), 3);
    }

    #[test]
    fn only_the_named_keys_are_answered_and_in_the_order_asked() {
        let answer = filtered(status(), &named(&["state", "name"]));
        let order: Vec<&str> = answer.iter().filter_map(|(key, _)| key.as_str()).collect();
        assert_eq!(order, vec!["state", "name"]);
    }

    #[test]
    fn a_key_the_status_does_not_have_is_left_out() {
        // Not filled in with a blank: an invented key looks like an answer.
        let answer = filtered(status(), &named(&["name", "nothing_reports_this"]));
        assert_eq!(answer.len(), 1);
    }

    #[test]
    fn a_key_named_twice_is_answered_once() {
        // The value is moved out of the status rather than copied, so the
        // repeat finds nothing. A dictionary with the same key twice was never
        // a useful answer, and no client asks for one.
        let answer = filtered(status(), &named(&["name", "name"]));
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[0].1, Value::Str("a torrent".to_owned()));
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn filtering_asks_for_the_keys_the_filter_reads() {
        // The grid asks for the columns it draws. Filtering by a tracker with
        // the Tracker column hidden used to build a status with no
        // `tracker_host` in it and match nothing.
        let asked = Some(vec!["name".to_owned(), "state".to_owned()]);
        let filter = Value::Dict(vec![(
            Value::Str("tracker_host".to_owned()),
            Value::Str("example.com".to_owned()),
        )]);
        assert!(keys_for(&asked, Some(&filter)).wants("tracker_host"));

        // And the search reads more than the name.
        let filter = Value::Dict(vec![(
            Value::Str("keyword".to_owned()),
            Value::Str("example".to_owned()),
        )]);
        let keys = keys_for(&asked, Some(&filter));
        assert!(keys.wants("tracker_host") && keys.wants("hash"));

        // A client that names no keys still gets all of them.
        assert!(keys_for(&None, Some(&filter)).wants("anything"));
    }

    fn status(state: &str, down: i64, up: i64) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        out.insert("state".to_owned(), Value::Str(state.to_owned()));
        out.insert("download_payload_rate".to_owned(), Value::Int(down));
        out.insert("upload_payload_rate".to_owned(), Value::Int(up));
        out.insert("name".to_owned(), Value::Str("a torrent".to_owned()));
        out
    }

    fn by_state(value: &str) -> Vec<(String, Vec<String>)> {
        vec![("state".to_owned(), vec![value.to_owned()])]
    }

    #[test]
    fn active_means_moving_bytes_rather_than_being_unpaused() {
        // A finished torrent that nobody is downloading from is not active,
        // however much of it is seeded. Counting it put every completed
        // torrent in the one category meant for what is worth watching.
        assert!(!matches_filter(
            &status("Seeding", 0, 0),
            &by_state("Active")
        ));
        assert!(matches_filter(
            &status("Seeding", 0, 4096),
            &by_state("Active")
        ));
        assert!(matches_filter(
            &status("Downloading", 8192, 0),
            &by_state("Active")
        ));
        // Paused cannot be active whatever the rates say, and they will be
        // zero, but the rule does not need a special case for it.
        assert!(!matches_filter(
            &status("Paused", 0, 0),
            &by_state("Active")
        ));
    }

    #[test]
    fn archive_rows_read_the_archive_state() {
        let with = |state: &str, archive: &str| {
            let mut out = status(state, 0, 0);
            out.insert("archive_state".to_owned(), Value::Str(archive.to_owned()));
            out
        };
        assert!(matches_filter(
            &with("Seeding", "archived"),
            &by_state(AR_SEEDING)
        ));
        assert!(!matches_filter(&with("Seeding", ""), &by_state(AR_SEEDING)));
        assert!(!matches_filter(
            &with("Paused", "archived"),
            &by_state(AR_SEEDING)
        ));
        assert!(matches_filter(
            &with("Paused", "syncing"),
            &by_state(ARCHIVING)
        ));
        assert!(matches_filter(
            &with("Moving", "archiving"),
            &by_state(ARCHIVING)
        ));
        assert!(!matches_filter(
            &with("Seeding", "archived"),
            &by_state(ARCHIVING)
        ));
        // Plain Seeding still has every seeder, archived or not.
        assert!(matches_filter(
            &with("Seeding", "archived"),
            &by_state("Seeding")
        ));
    }

    #[test]
    fn a_state_filter_is_still_the_state() {
        assert!(matches_filter(
            &status("Seeding", 0, 0),
            &by_state("Seeding")
        ));
        assert!(!matches_filter(
            &status("Seeding", 0, 0),
            &by_state("Downloading")
        ));
    }

    #[test]
    fn all_means_no_filter_on_that_field() {
        assert!(matches_filter(&status("Paused", 0, 0), &by_state("All")));
    }
}

/// A torrent option a label can set, at the value the configuration gives a
/// torrent with no label. What a torrent goes back to when it leaves one.
fn default_option(key: &str, defaults: &TorrentOptions) -> Option<Value> {
    Some(match key {
        "max_download_speed" => Value::Float64(defaults.max_download_speed),
        "max_upload_speed" => Value::Float64(defaults.max_upload_speed),
        "max_connections" => Value::Int(defaults.max_connections),
        "max_upload_slots" => Value::Int(defaults.max_upload_slots),
        "prioritize_first_last_pieces" => Value::Bool(defaults.prioritize_first_last),
        "auto_managed" => Value::Bool(defaults.auto_managed),
        "stop_at_ratio" => Value::Bool(defaults.stop_at_ratio),
        "stop_ratio" => Value::Float64(defaults.stop_ratio),
        "remove_at_ratio" => Value::Bool(defaults.remove_at_ratio),
        "move_completed" => Value::Bool(defaults.move_completed),
        "move_completed_path" => {
            Value::Str(defaults.move_completed_path.clone().unwrap_or_default())
        }
        _ => return None,
    })
}
