// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Martin Dolez

//! Profiles: behaviour comes from explicit fields, never from the profile's name.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::*;
use gpuq::arbiter::{Classes, IdleWait, Profile};
use tokio::time::Instant;

fn profiles(extra: &[(&str, Profile)]) -> Classes {
    let mut p: BTreeMap<String, Profile> = [
        ("realtime", 0),
        ("llm", 1),
        ("interactive", 2),
        ("background", 3),
        ("batch", 4),
    ]
    .into_iter()
    .map(|(k, v)| {
        (
            k.to_owned(),
            Profile {
                prio: v,
                ..Profile::default()
            },
        )
    })
    .collect();
    for (k, v) in extra {
        p.insert((*k).to_owned(), v.clone());
    }
    let aliases = [("comfyui".to_owned(), "interactive".to_owned())].into();
    Classes::with_profiles(p, aliases).unwrap()
}

#[tokio::test(start_paused = true)]
async fn idle_wait_comes_from_the_field_not_the_name() {
    // "batch" is in idle_wait_classes, but its profile says: no idle wait.
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(60.0);
        s.classes = profiles(&[(
            "batch",
            Profile {
                prio: 4,
                idle: IdleWait::For(Duration::ZERO),
                ..Profile::default()
            },
        )]);
    })
    .await;
    rig.chat("big").await;
    let t = Instant::now();
    let lease = rig.lease("batch", 6000, true, "job").await;
    assert!(t.elapsed() < secs(10.0), "waited {:?}", t.elapsed());
    drop(lease);
}

#[tokio::test(start_paused = true)]
async fn any_name_can_ask_for_the_full_idle_wait() {
    // A made-up profile not in idle_wait_classes waits the full idle time when it says so.
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(3.0);
        s.classes = profiles(&[(
            "sweep",
            Profile {
                prio: 2,
                idle: IdleWait::Idle,
                ..Profile::default()
            },
        )]);
    })
    .await;
    rig.chat("big").await;
    let t = Instant::now();
    let lease = rig.lease("sweep", 6000, true, "job").await;
    assert!(t.elapsed() >= secs(2.9), "waited {:?}", t.elapsed());
    drop(lease);
}

#[tokio::test(start_paused = true)]
async fn idle_wait_classes_still_work_as_shorthand() {
    // Default tuning lists background and batch: their profiles wait the idle time.
    let rig = Rig::start(|s| s.tuning.idle = secs(3.0)).await;
    assert_eq!(rig.handle.classes().idle_wait("batch"), IdleWait::Idle);
    assert_eq!(rig.handle.classes().idle_wait("interactive"), IdleWait::Auto);
    rig.chat("big").await;
    let t = Instant::now();
    let lease = rig.lease("batch", 6000, true, "job").await;
    assert!(t.elapsed() >= secs(2.9));
    drop(lease);
}

#[test]
fn aliases_resolve_to_their_profile() {
    let c = profiles(&[]);
    assert_eq!(c.resolve("comfyui"), Some(("interactive", true)));
    assert_eq!(c.resolve("interactive"), Some(("interactive", false)));
    assert_eq!(c.resolve("nope"), None);
    let bad = Classes::with_profiles(
        [("llm".to_owned(), Profile::default())].into(),
        [("x".to_owned(), "ghost".to_owned())].into(),
    );
    assert!(bad.is_err());
}
