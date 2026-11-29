// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-seeding: the same files, seeded on another tracker too.
//!
//! A tracker's rule names the trackers its torrents may also be seeded on
//! (`xseed_to`), and each of those says how it is searched (`torznab_url`, a
//! Prowlarr or Jackett Torznab address with its API key). A finished torrent
//! is looked for there by name; only a result of exactly the same size has its
//! .torrent downloaded. It is added over the same files in upload mode, so it
//! can read them but never write them, and it is kept only if its file list is
//! the same path for path and libtorrent's check finds every piece already
//! there. Anything else is removed, its files left alone: they are the other
//! torrent's.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::tracker::Settings;

/// Searches per pass. An indexer is somebody else's server, and a library of
/// a thousand finished torrents is not a thousand requests a minute.
pub const SEARCHES_PER_PASS: usize = 5;

/// The trackers a torrent from `host` may be cross-seeded on, with how each
/// is searched. A target with no search address is not one yet.
pub fn targets(settings: &Settings, host: &str) -> Vec<(String, String)> {
    let Some(options) = settings.options(host).filter(|options| options.xseed) else {
        return Vec::new();
    };
    options
        .xseed_to
        .split(',')
        .map(str::trim)
        .filter(|target| !target.is_empty() && *target != host)
        .filter_map(|target| {
            let options = settings.options(target).filter(|options| options.torznab)?;
            let url = options.torznab_url.trim();
            (!url.is_empty()).then(|| (target.to_owned(), url.to_owned()))
        })
        .collect()
}

/// The trackers named in a `xseed_to` that cannot be searched: not in the
/// settings, search switched off, or no search address.
pub fn unsearchable(settings: &Settings) -> Vec<String> {
    let mut out: Vec<String> = settings
        .trackers
        .iter()
        .filter(|(_, options)| options.xseed)
        .flat_map(|(host, options)| {
            options
                .xseed_to
                .split(',')
                .map(str::trim)
                .filter(move |target| !target.is_empty() && target != host)
        })
        .filter(|target| {
            settings
                .options(target)
                .is_none_or(|options| !options.torznab || options.torznab_url.trim().is_empty())
        })
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether any tracker cross-seeds anywhere it can.
pub fn any(settings: &Settings) -> bool {
    settings
        .trackers
        .keys()
        .any(|host| !targets(settings, host).is_empty())
}

/// The Torznab search for a name.
pub fn search_url(torznab: &str, name: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(torznab).ok()?;
    url.query_pairs_mut()
        .append_pair("t", "search")
        .append_pair("q", name);
    Some(url.into())
}

/// Whether two torrents lay out the same files: same paths, same sizes.
///
/// Exact, root folder included. A torrent whose folder is named differently
/// would look for the files somewhere else, find nothing and download into a
/// copy, which is not cross-seeding.
pub fn same_files(ours: &[(String, i64)], theirs: &[(String, i64)]) -> bool {
    let mut ours = ours.to_vec();
    let mut theirs = theirs.to_vec();
    ours.sort();
    theirs.sort();
    !ours.is_empty() && ours == theirs
}

/// When each torrent was last looked for on each tracker, so it is looked for
/// again every `xseed_retry_days` rather than every minute.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Searched(BTreeMap<String, f64>);

impl Searched {
    fn key(info_hash: &str, target: &str) -> String {
        format!("{info_hash} {target}")
    }

    /// Whether it is time to look for this torrent on this tracker.
    pub fn due(&self, info_hash: &str, target: &str, now: f64, every_days: f64) -> bool {
        self.0
            .get(&Self::key(info_hash, target))
            .is_none_or(|at| now - at >= every_days * 86_400.0)
    }

    pub fn remember(&mut self, info_hash: &str, target: &str, now: f64) {
        self.0.insert(Self::key(info_hash, target), now);
    }

    /// Forgets the torrents that are no longer here.
    pub fn keep_only(&mut self, here: &std::collections::BTreeSet<String>) {
        self.0.retain(|key, _| {
            key.split(' ')
                .next()
                .is_some_and(|hash| here.contains(hash))
        });
    }

    fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("state").join("xseed.json")
    }

    pub fn load(config_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(config_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) {
        let path = Self::path(config_dir);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| serde_json::to_vec(self).map_err(std::io::Error::other))
            .and_then(|body| std::fs::write(&path, body));
        if let Err(err) = written {
            tracing::warn!(error = %err, "could not write the cross-seed record");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_target_needs_the_switch_and_a_search_address() {
        let settings = Settings::from_config(Some(&json!({"trackers": {
            "a.example": {"xseed": true, "xseed_to": " b.example, c.example ,a.example,"},
            "b.example": {"torznab": true, "torznab_url": "http://prowlarr:9696/1/api?apikey=k"},
            "c.example": {"torznab": false, "torznab_url": "http://p/api"},
            "off.example": {"xseed": false, "xseed_to": "b.example"}
        }})));
        assert_eq!(
            targets(&settings, "a.example"),
            vec![(
                "b.example".to_owned(),
                "http://prowlarr:9696/1/api?apikey=k".to_owned()
            )]
        );
        assert!(targets(&settings, "off.example").is_empty());
        assert!(targets(&settings, "nobody.example").is_empty());
        assert_eq!(unsearchable(&settings), vec!["c.example".to_owned()]);
        assert!(any(&settings));
        assert!(!any(&Settings::default()));
    }

    #[test]
    fn the_search_keeps_the_api_key_and_escapes_the_name() {
        let url = search_url("http://p:9696/1/api?apikey=k", "A & B (2020)").unwrap();
        assert_eq!(
            url,
            "http://p:9696/1/api?apikey=k&t=search&q=A+%26+B+%282020%29"
        );
        assert!(search_url("not a url", "x").is_none());
    }

    #[test]
    fn files_match_path_for_path_and_size_for_size() {
        let ours = vec![("F/a.mkv".to_owned(), 10), ("F/a.nfo".to_owned(), 1)];
        let reordered = vec![("F/a.nfo".to_owned(), 1), ("F/a.mkv".to_owned(), 10)];
        assert!(same_files(&ours, &reordered));
        let renamed = vec![("G/a.mkv".to_owned(), 10), ("G/a.nfo".to_owned(), 1)];
        assert!(!same_files(&ours, &renamed));
        let resized = vec![("F/a.mkv".to_owned(), 10), ("F/a.nfo".to_owned(), 2)];
        assert!(!same_files(&ours, &resized));
        assert!(!same_files(&[], &[]));
    }

    #[test]
    fn a_torrent_is_searched_again_once_the_interval_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let day = 86_400.0;
        let mut searched = Searched::default();
        assert!(searched.due("abc", "b.example", 0.0, 7.0));
        searched.remember("abc", "b.example", 10.0 * day);
        searched.save(dir.path());

        let again = Searched::load(dir.path());
        assert!(!again.due("abc", "b.example", 16.0 * day, 7.0));
        assert!(again.due("abc", "b.example", 17.0 * day, 7.0));
        assert!(again.due("abc", "c.example", 10.0 * day, 7.0));

        let mut again = again;
        again.keep_only(&Default::default());
        assert!(again.due("abc", "b.example", 10.0 * day, 7.0));
    }

    #[test]
    fn the_interval_defaults_to_a_week_and_is_bounded() {
        assert_eq!(Settings::default().xseed_retry_days, 7.0);
        assert_eq!(
            Settings::from_config(Some(&json!({}))).xseed_retry_days,
            7.0
        );
        let hammering = Settings::from_config(Some(&json!({"xseed_retry_days": 0}))).sane();
        assert_eq!(hammering.xseed_retry_days, 1.0 / 24.0);
    }
}
