// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostic: how long a status sweep of N torrents takes.
//!
//! `cargo run --release --example status_bench -- 10000`
use std::time::{Duration, Instant};

use redeluge_libtorrent::{AddTorrent, Session, SessionSettings};

/// A single-file torrent with made-up piece hashes: enough for libtorrent to
/// hold it, nothing on disk.
fn torrent(i: usize) -> Vec<u8> {
    let pieces = 400usize;
    let mut out = Vec::new();
    out.extend_from_slice(b"d4:infod6:lengthi");
    out.extend_from_slice((pieces as u64 * 4 * 1024 * 1024).to_string().as_bytes());
    let name = format!("bench-{i:06}.mkv");
    out.extend_from_slice(format!("e4:name{}:{}", name.len(), name).as_bytes());
    out.extend_from_slice(b"12:piece lengthi4194304e6:pieces");
    out.extend_from_slice(format!("{}:", pieces * 20).as_bytes());
    let mut seed = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for _ in 0..pieces * 20 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.push(seed as u8);
    }
    out.extend_from_slice(b"ee");
    out
}

fn main() -> Result<(), redeluge_libtorrent::Error> {
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or(10_000);
    let mut session = Session::new(&SessionSettings::offline())?;
    let added = Instant::now();
    for i in 0..count {
        // Half paused, half running: a running torrent with nothing on disk
        // checks, fails to find files and sits there, which is as close to a
        // live library as an offline session gets.
        session.add_torrent(
            &AddTorrent::from_file(torrent(i), "/tmp/bench")
                .paused(i % 2 == 0)
                .auto_managed(false),
        )?;
    }
    println!("added {count} in {:?}", added.elapsed());
    for _ in 0..50 {
        session.wait_for_alert(Duration::from_millis(100));
        session.pop_alerts();
    }

    for (what, cheap) in [("all_torrent_status", false), ("all_torrent_states", true)] {
        let mut times = Vec::new();
        for _ in 0..10 {
            let start = Instant::now();
            let all = if cheap {
                session.all_torrent_states()
            } else {
                session.all_torrent_status()
            };
            times.push(start.elapsed());
            assert_eq!(all.len(), count);
        }
        times.sort();
        println!("{what} x{count}: median {:?}, max {:?}", times[5], times[9]);
    }
    Ok(())
}
