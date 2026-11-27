// SPDX-License-Identifier: GPL-3.0-or-later
//! Labels: the register of them, and the options each one carries.
//!
//! A torrent's label is a torrent option, kept with the torrent in
//! `torrent.rs`, and that is the whole of what a label *is*. This file is the
//! other half: the list of labels that exist even when nothing carries them,
//! and the per-label options the Label plugin let you set.
//!
//! Both halves are needed for a reason that has nothing to do with the
//! interface. Radarr, Sonarr and everything else built on Deluge's API ask the
//! daemon whether the Label plugin is enabled, then call `label.get_labels`,
//! `label.add` and `label.set_torrent`. Deriving the list from the torrents
//! that happen to exist cannot answer that: a label with nothing in it yet is
//! exactly the one those programs are about to use. So the list is stored.
//!
//! The shape is the plugin's own, under the `label` key of `core.conf`, so a
//! client that reads it back recognises what it gets.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/// What a label does to the torrents that carry it.
///
/// The plugin's own option set, name for name. The three `apply_*` switches
/// are what make the rest mean anything: a label with `apply_max` off carries
/// speed limits that are remembered and not imposed, which is how the plugin
/// let you prepare a label before using it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Options {
    #[serde(default)]
    pub apply_max: bool,
    #[serde(default = "minus_one_float")]
    pub max_download_speed: f64,
    #[serde(default = "minus_one_float")]
    pub max_upload_speed: f64,
    #[serde(default = "minus_one")]
    pub max_connections: i64,
    #[serde(default = "minus_one")]
    pub max_upload_slots: i64,
    #[serde(default)]
    pub prioritize_first_last: bool,

    #[serde(default)]
    pub apply_queue: bool,
    #[serde(default)]
    pub is_auto_managed: bool,
    #[serde(default)]
    pub stop_at_ratio: bool,
    #[serde(default = "two")]
    pub stop_ratio: f64,
    #[serde(default)]
    pub remove_at_ratio: bool,

    #[serde(default)]
    pub apply_move_completed: bool,
    #[serde(default)]
    pub move_completed: bool,
    #[serde(default)]
    pub move_completed_path: String,

    /// Throw away a download that never starts.
    ///
    /// The one rule here that deletes something nobody pressed a button for,
    /// so it is off until somebody turns it on for a label by name, and the
    /// state it acts on is deliberately narrow: nothing downloaded at all,
    /// while the torrent was actually trying. See [`Options::removes_stuck`].
    #[serde(default)]
    pub apply_stuck: bool,

    /// How long it has to have been trying, in hours.
    ///
    /// Counted in time the torrent spent active, not on the wall clock: a
    /// torrent that sat in the queue for a day, or that somebody paused over
    /// the weekend, has not been failing for a day.
    #[serde(default)]
    pub stuck_hours: f64,

    /// How far along a torrent of this label may be and still be taken.
    ///
    /// Percent. Zero, the default, is the rule this started as: only torrents
    /// that never downloaded a byte. A hundred takes anything that has stalled
    /// for the delay, whatever it got to first.
    #[serde(default)]
    pub stuck_max_progress: f64,

    /// `remove` or `pause`. Pausing is the default, here as globally: the
    /// action that deletes has to be the one somebody chose.
    #[serde(default = "pause")]
    pub stuck_action: String,

    /// The label a paused torrent is filed under. Empty to leave it alone.
    #[serde(default)]
    pub stuck_label: String,

    /// Delete its files along with it.
    ///
    /// On by default, which the tracker rule's equivalent is not, and the
    /// difference is the point: that one removes torrents that finished, where
    /// the files are the whole reason they exist. This one removes torrents
    /// that downloaded nothing, where "its files" is an empty directory and
    /// whatever libtorrent preallocated. Leaving those behind is how a
    /// download directory fills with the skeletons of torrents that never ran.
    #[serde(default = "yes")]
    pub stuck_remove_data: bool,

    /// Only take torrents the tracker says nobody has. See
    /// [`super::stuck::Rule::dead_only`].
    #[serde(default)]
    pub stuck_dead_only: bool,

    /// Send finished torrents to an archive target once they go quiet. See
    /// `archive.rs`. The other rules are unaffected: a removal with data
    /// deletes the files wherever they are, archive included.
    #[serde(default)]
    pub apply_archive: bool,
    /// The target's name, from the `archive` key.
    #[serde(default)]
    pub archive_target: String,
    /// Hours without a byte either way before the move. Zero moves a torrent
    /// as soon as it finishes.
    #[serde(default)]
    pub archive_after_hours: f64,
    /// When this label does not archive, bring its torrents that are on an
    /// archive back to the local disk. Off: a label change, which tracker
    /// rules make on their own, must not pull hundreds of gigabytes back onto
    /// a small disk unasked.
    #[serde(default)]
    pub restore_local: bool,

    /// Never let a rule of the daemon's take these torrents away.
    ///
    /// A label outranks a tracker. A tracker rule says what a tracker's terms
    /// are — "finished torrents go after a week" — and it is set for a whole
    /// domain; a label is somebody naming the exceptions by hand, torrent by
    /// torrent, and the more specific statement is the one that means
    /// something. So when a tracker rule is due to remove a torrent and its
    /// label says not to, nothing is removed.
    ///
    /// It covers every removal the daemon decides on its own: the tracker
    /// rule, and the stuck rule, which falls back to pausing rather than
    /// deleting. It also turns this label's own `remove_at_ratio` off, because
    /// a label that says both is a label contradicting itself and the safe
    /// half wins.
    ///
    /// What it does not cover is somebody pressing Remove. That is a person
    /// saying so about this torrent, now, and a setting is not an argument
    /// against it.
    #[serde(default)]
    pub never_remove: bool,

    // ------------------------------------------------ removal, as trackers
    /// The tracker rules' three removals, for a label: a finished torrent
    /// after a delay, a download whose tracker has been down too long, and a
    /// torrent that stopped transferring. Same fields, same meaning, as in
    /// `tracker.rs`; a tracker's own rule is asked first. `never_remove`
    /// turns all three off.
    #[serde(default)]
    pub auto_remove: bool,
    #[serde(default)]
    pub remove_after_hours: f64,
    #[serde(default)]
    pub remove_data: bool,
    #[serde(default)]
    pub remove_when_down: bool,
    #[serde(default = "a_day")]
    pub remove_down_hours: f64,
    #[serde(default = "yes")]
    pub remove_down_data: bool,
    #[serde(default)]
    pub remove_when_inactive: bool,
    #[serde(default = "a_day")]
    pub inactive_hours: f64,
    #[serde(default)]
    pub inactive_remove_data: bool,
    #[serde(default)]
    pub inactive_low_availability: bool,

    // ---------------------------------------------------------- seed time
    /// Stop or remove a finished torrent once it has seeded this long, counted
    /// in libtorrent's seeding time, which does not run while it is paused.
    #[serde(default)]
    pub apply_seed_time: bool,
    #[serde(default)]
    pub seed_hours: f64,
    /// `pause` or `remove`.
    #[serde(default = "pause")]
    pub seed_action: String,
    #[serde(default)]
    pub seed_remove_data: bool,
    /// No rule of the daemon's removes a finished torrent of this label before
    /// it has seeded this long: a private tracker's minimum, say. Zero is no
    /// minimum.
    #[serde(default)]
    pub min_seed_hours: f64,

    // ---------------------------------------------------------- exemptions
    /// Never paused by the idle-download rule.
    #[serde(default)]
    pub exempt_idle_pause: bool,
    /// Never paused by the disk-space rule. The disk can still fill: this is
    /// for a label somebody would rather see fail than wait.
    #[serde(default)]
    pub exempt_disk_space: bool,

    /// Keep these torrents out of the list until somebody asks for them.
    ///
    /// Not something the label does to its torrents: nothing is paused, moved
    /// or limited by it, and every other client still sees everything. It is a
    /// view rule, stored here because it belongs to the label rather than to
    /// one browser, and because a person with three thousand torrents wants
    /// the noisy label out of the way on every machine they open.
    #[serde(default)]
    pub hide_by_default: bool,

    /// Deluge's rule for labelling a torrent by its tracker: a new torrent
    /// with no label, announcing to one of `auto_add_trackers`, is put in this
    /// label. See [`Settings::auto_label_for`].
    #[serde(default)]
    pub auto_add: bool,
    #[serde(default)]
    pub auto_add_trackers: Vec<String>,
}

fn minus_one() -> i64 {
    -1
}
fn minus_one_float() -> f64 {
    -1.0
}
fn two() -> f64 {
    2.0
}
fn yes() -> bool {
    true
}
fn a_day() -> f64 {
    24.0
}
fn pause() -> String {
    "pause".to_owned()
}

impl Default for Options {
    fn default() -> Self {
        Self {
            apply_max: false,
            max_download_speed: -1.0,
            max_upload_speed: -1.0,
            max_connections: -1,
            max_upload_slots: -1,
            prioritize_first_last: false,
            apply_queue: false,
            is_auto_managed: false,
            stop_at_ratio: false,
            stop_ratio: 2.0,
            remove_at_ratio: false,
            apply_move_completed: false,
            move_completed: false,
            move_completed_path: String::new(),
            apply_stuck: false,
            stuck_hours: 0.0,
            stuck_max_progress: 0.0,
            stuck_action: pause(),
            stuck_label: String::new(),
            stuck_remove_data: true,
            stuck_dead_only: false,
            apply_archive: false,
            archive_target: String::new(),
            archive_after_hours: 0.0,
            restore_local: false,
            never_remove: false,
            auto_remove: false,
            remove_after_hours: 0.0,
            remove_data: false,
            remove_when_down: false,
            remove_down_hours: 24.0,
            remove_down_data: true,
            remove_when_inactive: false,
            inactive_hours: 24.0,
            inactive_remove_data: false,
            inactive_low_availability: false,
            apply_seed_time: false,
            seed_hours: 0.0,
            seed_action: pause(),
            seed_remove_data: false,
            min_seed_hours: 0.0,
            exempt_idle_pause: false,
            exempt_disk_space: false,
            hide_by_default: false,
            auto_add: false,
            auto_add_trackers: Vec::new(),
        }
    }
}

impl Options {
    /// The torrent options this label imposes, as `core.set_torrent_options`
    /// would take them.
    ///
    /// Only the groups whose `apply_*` switch is on. An empty result means the
    /// label names a group and changes nothing about the torrents in it, which
    /// is the common case and is not a mistake.
    pub fn to_torrent_options(&self) -> Vec<(String, Json)> {
        let mut out: Vec<(String, Json)> = Vec::new();

        if self.apply_max {
            out.push((
                "max_download_speed".into(),
                json_number(self.max_download_speed),
            ));
            out.push((
                "max_upload_speed".into(),
                json_number(self.max_upload_speed),
            ));
            out.push(("max_connections".into(), Json::from(self.max_connections)));
            out.push(("max_upload_slots".into(), Json::from(self.max_upload_slots)));
            out.push((
                "prioritize_first_last_pieces".into(),
                Json::Bool(self.prioritize_first_last),
            ));
        }

        if self.apply_queue {
            out.push(("auto_managed".into(), Json::Bool(self.is_auto_managed)));
            out.push(("stop_at_ratio".into(), Json::Bool(self.stop_at_ratio)));
            out.push(("stop_ratio".into(), json_number(self.stop_ratio)));
            // The protection wins over this label's own ratio rule: a label
            // that says "never remove these" and "remove these at a ratio" is
            // contradicting itself, and the half that keeps the torrent is the
            // half to obey.
            out.push((
                "remove_at_ratio".into(),
                Json::Bool(self.remove_at_ratio && !self.never_remove),
            ));
        }

        if self.apply_move_completed {
            out.push(("move_completed".into(), Json::Bool(self.move_completed)));
            out.push((
                "move_completed_path".into(),
                Json::String(self.move_completed_path.clone()),
            ));
        }

        out
    }

    /// Whether a rule of the daemon's may remove these torrents.
    pub fn may_remove(&self) -> bool {
        !self.never_remove
    }

    /// Whether this label throws away downloads that never start.
    ///
    /// The switch alone, because zero hours is a legitimate thing to ask for:
    /// it means the next sweep takes anything that has done nothing since it
    /// was started, which is what somebody watching a dead tracker's torrents
    /// pile up actually wants.
    pub fn removes_stuck(&self) -> bool {
        self.apply_stuck
    }

    /// This label's own stuck rule, if it has one.
    ///
    /// `None` means the daemon's rule applies to this label's torrents. The
    /// way a label keeps them is `never_remove`, which the sweep turns into a
    /// pause.
    /// This label's removal rules, in the shape the tracker rules take, or
    /// nothing when none is on or the label forbids removals.
    pub fn removal_rule(&self) -> Option<super::tracker::Options> {
        if self.never_remove
            || !(self.auto_remove || self.remove_when_down || self.remove_when_inactive)
        {
            return None;
        }
        Some(
            super::tracker::Options {
                auto_remove: self.auto_remove,
                remove_after_hours: self.remove_after_hours,
                remove_data: self.remove_data,
                remove_when_down: self.remove_when_down,
                remove_down_hours: self.remove_down_hours,
                remove_down_data: self.remove_down_data,
                remove_when_inactive: self.remove_when_inactive,
                inactive_hours: self.inactive_hours,
                inactive_remove_data: self.inactive_remove_data,
                inactive_low_availability: self.inactive_low_availability,
                ..super::tracker::Options::default()
            }
            .sane(),
        )
    }

    /// The seed-time limit, in seconds, and whether reaching it removes
    /// (with or without files) rather than pauses.
    pub fn seed_limit(&self) -> Option<(i64, Option<bool>)> {
        if !self.apply_seed_time || self.seed_hours.is_nan() || self.seed_hours < 0.0 {
            return None;
        }
        let remove =
            (self.seed_action == "remove" && !self.never_remove).then_some(self.seed_remove_data);
        Some(((self.seed_hours * 3600.0) as i64, remove))
    }

    pub fn stuck_rule(&self) -> Option<super::stuck::Rule> {
        self.apply_stuck.then(|| super::stuck::Rule {
            hours: self.stuck_hours,
            max_progress: self.stuck_max_progress,
            action: super::stuck::Action::parse(&self.stuck_action),
            label: crate::core::normalise_label(self.stuck_label.trim()),
            remove_data: self.stuck_remove_data,
            dead_only: self.stuck_dead_only,
        })
    }
}

impl Options {
    /// Where this label brings archived torrents back to, when it does: its
    /// own completed folder if it has one, else `download`.
    pub fn restore_to(&self, download: &str) -> Option<String> {
        if !self.restore_local || self.archive_rule().is_some() {
            return None;
        }
        let own = self.move_completed_path.trim();
        Some(
            if self.apply_move_completed && self.move_completed && !own.is_empty() {
                own.to_owned()
            } else {
                download.to_owned()
            },
        )
    }

    /// Where this label archives to and after how long idle, when it does.
    pub fn archive_rule(&self) -> Option<(&str, f64)> {
        let target = self.archive_target.trim();
        let hours = if self.archive_after_hours.is_finite() {
            self.archive_after_hours.clamp(0.0, 87_600.0)
        } else {
            0.0
        };
        (self.apply_archive && !target.is_empty()).then_some((target, hours))
    }
}

fn json_number(value: f64) -> Json {
    serde_json::Number::from_f64(value)
        .map(Json::Number)
        .unwrap_or_else(|| Json::from(-1))
}

/// The `label` key of `core.conf`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    /// Every label that exists, by its id, whether or not a torrent carries it.
    #[serde(default)]
    pub labels: BTreeMap<String, Options>,
}

impl Settings {
    pub fn from_config(value: Option<&Json>) -> Self {
        match value {
            Some(value) => {
                serde_json::from_value(super::without_nulls(value)).unwrap_or_else(|err| {
                    super::warn_malformed("label", &err.to_string());
                    Self::default()
                })
            }
            None => Self::default(),
        }
    }

    pub fn default_json() -> Json {
        serde_json::to_value(Self::default()).expect("the defaults serialise")
    }

    pub fn to_json(&self) -> Json {
        serde_json::to_value(self).expect("the settings serialise")
    }

    /// The labels, sorted, which is the order `label.get_labels` answers in.
    pub fn names(&self) -> Vec<String> {
        self.labels.keys().cloned().collect()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.labels.contains_key(id)
    }

    /// Adds a label. Answers whether it was new.
    pub fn add(&mut self, id: &str) -> bool {
        if self.labels.contains_key(id) {
            return false;
        }
        self.labels.insert(id.to_owned(), Options::default());
        true
    }

    /// Removes a label. Answers whether there was one.
    pub fn remove(&mut self, id: &str) -> bool {
        self.labels.remove(id).is_some()
    }

    pub fn options(&self, id: &str) -> Option<&Options> {
        self.labels.get(id)
    }

    /// Whether this label forbids the daemon's own removals.
    ///
    /// A torrent with no label, or one whose label the register does not know,
    /// is not protected: the protection is something somebody turned on for a
    /// label by name.
    pub fn never_removes(&self, label: &str) -> bool {
        self.options(label)
            .is_some_and(|options| options.never_remove)
    }

    /// Whether the idle-download rule leaves this label's torrents alone.
    pub fn exempt_from_idle(&self, label: &str) -> bool {
        self.options(label)
            .is_some_and(|options| options.exempt_idle_pause)
    }

    /// Whether the disk-space rule leaves this label's torrents alone.
    pub fn exempt_from_space(&self, label: &str) -> bool {
        self.options(label)
            .is_some_and(|options| options.exempt_disk_space)
    }

    /// How long this label's finished torrents must seed before any rule of
    /// the daemon's removes them, in seconds.
    pub fn min_seed_secs(&self, label: &str) -> i64 {
        self.options(label).map_or(0, |options| {
            (options.min_seed_hours.max(0.0) * 3600.0) as i64
        })
    }

    /// Whether any label has its archive switch on, with a target or not.
    pub fn any_archive_rule(&self) -> bool {
        self.labels.values().any(|options| options.apply_archive)
    }

    /// Whether any label has a rule the tracker sweep carries out: removal,
    /// seed time, or labelling new torrents by tracker.
    pub fn any_sweep_rule(&self) -> bool {
        self.labels.values().any(|options| {
            options.removal_rule().is_some() || options.seed_limit().is_some() || options.auto_add
        })
    }

    /// Whether any label at all throws away downloads that never start.
    ///
    /// Checked before the sweep walks the library, because nothing configured
    /// is the normal case and a status pass over three thousand torrents once
    /// a minute is not free.
    pub fn any_stuck_rule(&self) -> bool {
        self.labels.values().any(Options::removes_stuck)
    }

    /// The label a new torrent goes in by its tracker: Deluge's `auto_add`.
    ///
    /// A tracker listed as `example.org` takes its subdomains too, the way
    /// the sidebar groups them. The first label, by name, that lists it.
    pub fn auto_label_for(&self, host: &str) -> Option<&str> {
        let host = host.to_ascii_lowercase();
        self.labels.iter().find_map(|(name, options)| {
            let listed = options.auto_add
                && options.auto_add_trackers.iter().any(|wanted| {
                    let wanted = wanted.trim().to_ascii_lowercase();
                    !wanted.is_empty() && (host == wanted || host.ends_with(&format!(".{wanted}")))
                });
            listed.then_some(name.as_str())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_label_claims_the_new_torrents_of_the_trackers_it_lists() {
        let settings = Settings::from_config(Some(&json!({"labels": {
            "tv": {"auto_add": true, "auto_add_trackers": ["Example.org"]},
            "off": {"auto_add": false, "auto_add_trackers": ["other.net"]},
        }})));
        assert_eq!(settings.auto_label_for("tracker.example.org"), Some("tv"));
        assert_eq!(settings.auto_label_for("example.org"), Some("tv"));
        assert_eq!(settings.auto_label_for("notexample.org"), None);
        assert_eq!(
            settings.auto_label_for("other.net"),
            None,
            "its switch is off"
        );
    }

    #[test]
    fn a_label_that_refuses_removal_says_so_by_name() {
        // Only a label the register knows and that has the switch on. A
        // torrent with no label, or one under a label nobody configured, is
        // not protected by accident.
        let mut settings = Settings::default();
        settings.add("keep");
        settings.add("ordinary");
        settings
            .labels
            .get_mut("keep")
            .expect("the label")
            .never_remove = true;

        assert!(settings.never_removes("keep"));
        assert!(!settings.never_removes("ordinary"));
        assert!(!settings.never_removes(""));
        assert!(!settings.never_removes("a label that does not exist"));
    }

    #[test]
    fn a_label_that_refuses_removal_turns_its_own_ratio_rule_off() {
        // Both switches on is a label contradicting itself. The half that
        // keeps the torrent is the half to obey, and it has to be applied
        // where the torrent options are built, because the share-ratio rule
        // reads those and nothing else.
        let options = Options {
            apply_queue: true,
            stop_at_ratio: true,
            remove_at_ratio: true,
            never_remove: true,
            ..Options::default()
        };
        let applied = options.to_torrent_options();
        let removes = applied
            .iter()
            .find(|(key, _)| key == "remove_at_ratio")
            .map(|(_, value)| value.clone());
        assert_eq!(removes, Some(Json::Bool(false)));
        // And the rest of the group is untouched: this is not an excuse to
        // stop seeding to the ratio that was asked for.
        assert!(applied
            .iter()
            .any(|(key, value)| key == "stop_at_ratio" && *value == Json::Bool(true)));
    }

    #[test]
    fn a_label_that_allows_removal_keeps_its_ratio_rule() {
        let options = Options {
            apply_queue: true,
            remove_at_ratio: true,
            ..Options::default()
        };
        assert!(options
            .to_torrent_options()
            .iter()
            .any(|(key, value)| key == "remove_at_ratio" && *value == Json::Bool(true)));
    }

    #[test]
    fn the_protection_survives_a_round_trip_through_the_config() {
        // It lives under the `label` key of core.conf like everything else
        // here, and a setting that is written and not read back is a setting
        // that turns itself off on the next restart.
        let mut settings = Settings::default();
        settings.add("keep");
        settings
            .labels
            .get_mut("keep")
            .expect("the label")
            .never_remove = true;

        let stored = settings.to_json();
        let read = Settings::from_config(Some(&stored));
        assert!(read.never_removes("keep"));
    }

    #[test]
    fn a_label_with_no_switches_on_imposes_nothing() {
        // The common case: a label names a group and leaves the torrents in it
        // alone. It must not quietly reset their limits to the defaults.
        assert!(Options::default().to_torrent_options().is_empty());
    }

    #[test]
    fn each_group_is_applied_only_when_its_switch_is_on() {
        let mut options = Options {
            apply_max: true,
            max_download_speed: 500.0,
            ..Options::default()
        };
        let applied: Vec<String> = options
            .to_torrent_options()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert!(applied.contains(&"max_download_speed".to_owned()));
        assert!(!applied.contains(&"move_completed".to_owned()));

        options.apply_move_completed = true;
        options.move_completed = true;
        options.move_completed_path = "/done".to_owned();
        let applied: BTreeMap<String, Json> = options.to_torrent_options().into_iter().collect();
        assert_eq!(
            applied.get("move_completed_path"),
            Some(&Json::String("/done".to_owned()))
        );
    }

    #[test]
    fn the_register_holds_a_label_nothing_carries() {
        // The whole reason it exists: Radarr adds a label and only then starts
        // putting torrents in it.
        let mut settings = Settings::default();
        assert!(settings.add("radarr"));
        assert!(!settings.add("radarr"), "adding twice should say so");
        assert_eq!(settings.names(), vec!["radarr".to_owned()]);
        assert!(settings.remove("radarr"));
        assert!(!settings.remove("radarr"));
    }

    #[test]
    fn a_label_hands_its_own_rule_to_the_sweep() {
        // The arithmetic is `stuck.rs`'s and tested there. What a label owes
        // is the three numbers, unchanged.
        let options = Options {
            apply_stuck: true,
            stuck_hours: 4.0,
            stuck_max_progress: 5.0,
            stuck_remove_data: false,
            ..Options::default()
        };
        let rule = options.stuck_rule().expect("a rule");
        assert_eq!(rule.hours, 4.0);
        assert_eq!(rule.max_progress, 5.0);
        assert!(!rule.remove_data);
        assert_eq!(rule.seconds(), 4.0 * 3600.0);
    }

    #[test]
    fn a_label_with_the_rule_off_has_no_rule_of_its_own() {
        // `None` is read by the sweep as "the daemon's rule applies".
        assert!(Options::default().stuck_rule().is_none());
    }

    #[test]
    fn the_stuck_rule_takes_the_files_unless_told_not_to() {
        // The opposite default to the tracker rule's, and deliberately: that
        // one removes torrents that finished, where the files are the point.
        // This one removes torrents that downloaded nothing.
        assert!(Options::default().stuck_remove_data);

        // An entry written by an older build has no key for it, and must not
        // read as "keep the files" by accident of serde's bool default.
        let stored = json!({"labels": {"dead": {"apply_stuck": true}}});
        let settings = Settings::from_config(Some(&stored));
        let options = settings.options("dead").expect("the label");
        assert!(options.stuck_remove_data);
    }

    #[test]
    fn the_sweep_is_skipped_when_no_label_asks_for_it() {
        // Behind this check is a status pass over the whole library, once a
        // minute, for a feature almost nobody turns on.
        let mut settings = Settings::default();
        settings.add("films");
        assert!(!settings.any_stuck_rule());

        settings
            .labels
            .get_mut("films")
            .expect("the label")
            .apply_stuck = true;
        assert!(settings.any_stuck_rule());
    }

    #[test]
    fn archived_torrents_come_back_only_when_asked_and_only_without_archive() {
        let off = Options::default();
        assert_eq!(off.restore_to("/downloads"), None, "off by default");

        let asked = Options {
            restore_local: true,
            ..Options::default()
        };
        assert_eq!(
            asked.restore_to("/downloads").as_deref(),
            Some("/downloads")
        );

        let own_folder = Options {
            restore_local: true,
            apply_move_completed: true,
            move_completed: true,
            move_completed_path: "/films".to_owned(),
            ..Options::default()
        };
        assert_eq!(
            own_folder.restore_to("/downloads").as_deref(),
            Some("/films")
        );

        // A label that archives is not one that brings things back.
        let archives = Options {
            restore_local: true,
            apply_archive: true,
            archive_target: "s4".to_owned(),
            ..Options::default()
        };
        assert_eq!(archives.restore_to("/downloads"), None);
    }

    #[test]
    fn the_stuck_rule_is_not_a_torrent_option() {
        // It is something the daemon does to the torrent, not a setting the
        // torrent carries. Sending it to `core.set_torrent_options` would be
        // an unknown key at best.
        let options = Options {
            apply_stuck: true,
            stuck_hours: 4.0,
            ..Options::default()
        };
        assert!(options.to_torrent_options().is_empty());
    }

    #[test]
    fn the_plugins_own_config_shape_round_trips() {
        let stored = json!({
            "labels": {
                "films": {
                    "apply_move_completed": true,
                    "move_completed": true,
                    "move_completed_path": "/films"
                }
            }
        });
        let settings = Settings::from_config(Some(&stored));
        let options = settings.options("films").expect("the label");
        assert!(options.apply_move_completed);
        assert_eq!(options.move_completed_path, "/films");
        // Defaults fill in the rest rather than the label being discarded.
        assert_eq!(options.max_download_speed, -1.0);
    }

    #[test]
    fn hiding_a_label_changes_nothing_about_its_torrents() {
        // The point of the option: it decides what a list shows, and must not
        // touch a single torrent. A hidden label that also paused things would
        // be a very unpleasant surprise.
        let options = Options {
            hide_by_default: true,
            ..Options::default()
        };
        assert!(options.to_torrent_options().is_empty());

        let settings = Settings::from_config(Some(&json!({
            "labels": {"noise": {"hide_by_default": true}, "films": {}}
        })));
        assert!(
            settings
                .options("noise")
                .expect("the label")
                .hide_by_default
        );
        assert!(
            !settings
                .options("films")
                .expect("the label")
                .hide_by_default,
            "a label that says nothing is visible"
        );
    }

    #[test]
    fn a_malformed_value_is_the_defaults_rather_than_an_error() {
        let settings = Settings::from_config(Some(&json!({"labels": "not a map"})));
        assert!(settings.names().is_empty());
    }
}
