// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Martin Dolez

//! Class rules: behaviour comes from explicit fields, never from the class name.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::*;
use gpuq::arbiter::{ClassRules, Classes, IdleWait, Vram};
use tokio::time::Instant;

fn with_rules(extra: &[(&str, ClassRules)]) -> Classes {
    let mut p: BTreeMap<String, ClassRules> = [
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
            ClassRules {
                prio: v,
                ..ClassRules::default()
            },
        )
    })
    .collect();
    for (k, v) in extra {
        p.insert((*k).to_owned(), v.clone());
    }
    let aliases = [("comfyui".to_owned(), "interactive".to_owned())].into();
    Classes::with_rules(p, aliases).unwrap()
}

#[tokio::test(start_paused = true)]
async fn idle_wait_comes_from_the_field_not_the_name() {
    // "batch" is in idle_wait_classes, but its class says: no idle wait.
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(60.0);
        s.classes = with_rules(&[(
            "batch",
            ClassRules {
                prio: 4,
                idle: IdleWait::For(Duration::ZERO),
                ..ClassRules::default()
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
    // A made-up class not in idle_wait_classes waits the full idle time when it says so.
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(3.0);
        s.classes = with_rules(&[(
            "sweep",
            ClassRules {
                prio: 2,
                idle: IdleWait::Idle,
                ..ClassRules::default()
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
    // Default tuning lists background and batch: their classes wait the idle time.
    let rig = Rig::start(|s| s.tuning.idle = secs(3.0)).await;
    assert_eq!(rig.handle.classes().idle_wait("batch"), IdleWait::Idle);
    assert_eq!(
        rig.handle.classes().idle_wait("interactive"),
        IdleWait::Auto
    );
    rig.chat("big").await;
    let t = Instant::now();
    let lease = rig.lease("batch", 6000, true, "job").await;
    assert!(t.elapsed() >= secs(2.9));
    drop(lease);
}

fn voice(max_wait: f64, preempts: &[&str]) -> (&'static str, ClassRules) {
    (
        "voice",
        ClassRules {
            prio: 2,
            idle: IdleWait::Idle,
            max_wait: Some(secs(max_wait)),
            preempts: preempts.iter().map(|s| (*s).to_owned()).collect(),
            yieldable: Some(true),
            ..ClassRules::default()
        },
    )
}

#[tokio::test(start_paused = true)]
async fn max_wait_preempts_an_idle_llm() {
    // Voice would wait the 100 s idle time; past max_wait (1 s) only the gap counts.
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(100.0);
        s.classes = with_rules(&[voice(1.0, &["llm"])]);
    })
    .await;
    rig.chat("big").await;
    let t = Instant::now();
    let lease = rig.lease("voice", 7000, true, "gpu-tts").await;
    assert!(
        t.elapsed() >= secs(1.0) && t.elapsed() < secs(3.0),
        "{:?}",
        t.elapsed()
    );
    let hist: Vec<String> = rig
        .status()
        .await
        .history
        .into_iter()
        .map(|h| h.msg)
        .collect();
    assert!(
        hist.iter()
            .any(|m| m.contains("voice/gpu-tts waited past max_wait")),
        "{hist:?}"
    );
    drop(lease);
}

#[tokio::test(start_paused = true)]
async fn max_wait_without_llm_in_preempts_keeps_waiting() {
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(100.0);
        s.classes = with_rules(&[voice(1.0, &[])]);
    })
    .await;
    rig.chat("big").await;
    let acq = rig.spawn_acquire("voice", Vram::Mib(7000), true, "gpu-tts");
    tokio::time::sleep(secs(10.0)).await;
    assert!(!acq.is_finished());
    let st = rig.status().await;
    assert!(
        st.queue[0].why.contains("max_wait exceeded") || st.queue[0].why.contains("100s idle"),
        "{}",
        st.queue[0].why
    );
    acq.abort();
}

#[tokio::test(start_paused = true)]
async fn in_flight_llm_requests_finish_before_voice_preempts() {
    let rig = Rig::start(|s| {
        s.tuning.idle = secs(100.0);
        s.classes = with_rules(&[voice(0.5, &["llm"])]);
    })
    .await;
    let busy = rig.spawn_chat_with("big", 10, ms(300)); // ~3 s of generation
    rig.wait_for(|st, _| st.inflight_llm == 1).await;
    let acq = rig.spawn_acquire("voice", Vram::Mib(7000), true, "gpu-tts");
    let lease = granted(acq).await;
    assert!(busy.is_finished());
    drop(lease);
}

#[tokio::test(start_paused = true)]
async fn max_wait_asks_preempted_classes_to_yield_even_at_equal_priority() {
    let rig = Rig::start(|s| s.classes = with_rules(&[voice(1.0, &["interactive"])])).await;
    let holder = rig.lease("interactive", 20000, true, "render").await;
    let acq = rig.spawn_acquire("voice", Vram::Mib(7000), true, "gpu-tts");
    tokio::time::sleep(secs(0.5)).await;
    assert!(!holder.yield_requested()); // same priority: not asked before max_wait
    rig.wait_for(|_, _| holder.yield_requested()).await;
    drop(holder);
    drop(granted(acq).await);
}

#[test]
fn aliases_resolve_to_their_class() {
    let c = with_rules(&[]);
    assert_eq!(c.resolve("comfyui"), Some(("interactive", true)));
    assert_eq!(c.resolve("interactive"), Some(("interactive", false)));
    assert_eq!(c.resolve("nope"), None);
    let bad = Classes::with_rules(
        [("llm".to_owned(), ClassRules::default())].into(),
        [("x".to_owned(), "ghost".to_owned())].into(),
    );
    assert!(bad.is_err());
}

#[tokio::test(start_paused = true)]
async fn reload_applies_new_classes_and_rules() {
    let rig = Rig::start(|s| s.tuning.idle = secs(100.0)).await;
    assert!(rig.handle.classes().rules("voice").is_none());
    let mut s = base_settings();
    s.tuning.idle = secs(100.0);
    s.classes = with_rules(&[voice(1.0, &["llm"])]);
    rig.handle.reload(s).unwrap();
    assert_eq!(
        rig.handle.classes().rules("voice").unwrap().max_wait,
        Some(secs(1.0))
    );
    rig.chat("big").await;
    let t = Instant::now();
    drop(rig.lease("voice", 7000, true, "gpu-tts").await);
    assert!(t.elapsed() < secs(3.0), "{:?}", t.elapsed());
}

#[tokio::test(start_paused = true)]
async fn wait_stats_are_kept_only_when_asked() {
    let rig = Rig::start(|_| {}).await;
    drop(rig.lease("interactive", 1000, false, "a").await);
    assert!(rig.status().await.wait_stats.is_none());
    let rig = Rig::start(|s| s.tuning.wait_stats = true).await;
    drop(rig.lease("interactive", 1000, false, "a").await);
    rig.chat("big").await;
    let ws = rig.status().await.wait_stats.unwrap();
    assert_eq!(ws["interactive"].count, 1);
    assert_eq!(ws["llm"].count, 1);
}
