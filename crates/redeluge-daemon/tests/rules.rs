// SPDX-License-Identifier: GPL-3.0-or-later
//! What the rules leave behind: a label's options when a torrent leaves it,
//! and the rules' clocks across a restart.

use std::sync::Arc;

use redeluge_daemon::auth::{AuthLevel, AuthManager};
use redeluge_daemon::config::Config;
use redeluge_daemon::core::Core;
use redeluge_daemon::events::Event;
use redeluge_daemon::manager::Manager;
use redeluge_daemon::rpc::{CallContext, Rpc};
use redeluge_libtorrent::SessionSettings;
use redeluge_rencode::Value;

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

fn start(dir: &std::path::Path) -> Arc<Core> {
    let config = Config::load(dir).expect("a config");
    let auth = AuthManager::open(dir).expect("an auth file");
    let (events, _) = tokio::sync::broadcast::channel::<Event>(64);
    let manager = Manager::start(dir.to_path_buf(), SessionSettings::offline(), events)
        .expect("the manager starts");
    Core::new(manager, config, auth, dir.to_path_buf())
}

fn admin() -> CallContext {
    CallContext {
        session_id: 1,
        username: "localclient".to_owned(),
        level: AuthLevel::Admin,
        peer: "127.0.0.1:0".to_owned(),
    }
}

async fn call(core: &Core, method: &str, args: Vec<Value>) -> Value {
    core.call(&admin(), method, args, Vec::new())
        .await
        .unwrap_or_else(|err| panic!("{method} refused: {err:?}"))
}

fn dict(pairs: &[(&str, Value)]) -> Value {
    Value::Dict(
        pairs
            .iter()
            .map(|(key, value)| (Value::Str((*key).to_owned()), value.clone()))
            .collect(),
    )
}

async fn download_limit(core: &Core) -> f64 {
    core.manager
        .with(|state| state.torrents[ID].options.max_download_speed)
        .await
        .expect("the manager answers")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_leaves_a_label_loses_what_the_label_imposed() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let core = start(dir.path());
    call(
        &core,
        "core.add_torrent_magnet",
        vec![
            Value::Str(format!("magnet:?xt=urn:btih:{ID}")),
            Value::Dict(Vec::new()),
        ],
    )
    .await;
    call(&core, "label.add", vec![Value::Str("slow".into())]).await;
    call(
        &core,
        "label.set_options",
        vec![
            Value::Str("slow".into()),
            dict(&[
                ("apply_max", Value::Bool(true)),
                ("max_download_speed", Value::Float64(50.0)),
            ]),
        ],
    )
    .await;

    call(
        &core,
        "label.set_torrent",
        vec![Value::Str(ID.into()), Value::Str("slow".into())],
    )
    .await;
    assert_eq!(download_limit(&core).await, 50.0);

    call(
        &core,
        "label.set_torrent",
        vec![Value::Str(ID.into()), Value::Str(String::new())],
    )
    .await;
    assert_eq!(
        download_limit(&core).await,
        -1.0,
        "back to the configured default, which is no limit"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rules_clocks_survive_a_restart() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    {
        let core = start(dir.path());
        core.manager
            .with(|state| {
                state.idle_since.insert(ID.to_owned(), 1234.5);
            })
            .await
            .expect("the manager answers");
        // Dropping the last handle stops the session thread, which saves.
    }

    let core = start(dir.path());
    let since = core
        .manager
        .with(|state| state.idle_since.get(ID).copied())
        .await
        .expect("the manager answers");
    assert_eq!(since, Some(1234.5));
}
