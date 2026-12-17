// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Martin Dolez

//! `[class.<name>]`: optional, explicit behaviour for a class.
//!
//! A `[class.<name>]` section may
//! add behaviour to a class or define a new one; its name drives nothing by itself.

use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::arbiter::{ClassVram, IdleWait};

/// One `[class.<name>]` table. Every field is optional.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClassCfg {
    /// Lower number = more important, same scale as `[classes]` (llm = 1). Overrides the
    /// `[classes]` entry of the same name; required for a class not in `[classes]` or built in.
    pub priority: Option<u32>,
    /// `"idle"` (the full `[llm] idle_s`), `"gap"` (the gap after the last LLM request),
    /// or a time such as `"0s"` or `"2m"`.
    #[serde(deserialize_with = "idle_wait")]
    pub wait_for_llm_idle: Option<IdleWait>,
    /// Longest a lease should wait in the queue, e.g. `"20s"`.
    #[serde(deserialize_with = "opt_duration")]
    pub max_wait: Option<Duration>,
    /// Classes (or `"llm"` for an idle LLM) this one may push out once `max_wait` is over.
    pub preempts: Vec<String>,
    /// Default for leases that do not say whether they yield.
    pub yieldable: Option<bool>,
    /// Default VRAM for leases that do not declare it: a size, `"all"`, or `"measure"`.
    pub vram: Option<String>,
    /// While held, nothing else is granted on its cards (LLM requests wait). Granted as soon
    /// as no other lease and no LLM is on the card, whatever VRAM other processes use.
    pub exclusive: bool,
    /// Classes whose running leases are ended when a lease of this class is requested; their
    /// clients are told (`revoked`) and stop.
    pub evict: Vec<String>,
    /// Unload the LLM at once for this class, without waiting for it to be idle (in-flight
    /// requests still finish).
    pub unload_llm: bool,
    /// Classes (or `"llm"`) refused at once while a lease of this class is held or queued,
    /// instead of queueing; the refusal carries `deny_hint`.
    pub deny: Vec<String>,
    /// Told to the refused clients, e.g. "use the CPU fallback".
    pub deny_hint: Option<String>,
    /// Command (argv) run when a lease of this class is granted, and when it ends. Not
    /// waited for; gets GPUQ_LEASE, GPUQ_CLASS, GPUQ_NAME in its environment.
    pub on_hold: Vec<String>,
    pub on_release: Vec<String>,
    /// Old class names that mean this class; using one logs a deprecation line.
    pub aliases: Vec<String>,
    /// Free text for humans (`check-config`, `status`).
    pub description: Option<String>,
}

impl ClassCfg {
    pub fn vram_default(&self) -> Result<Option<ClassVram>, String> {
        match self.vram.as_deref() {
            None => Ok(None),
            Some(s) if s.trim().eq_ignore_ascii_case("measure") => Ok(Some(ClassVram::Measure)),
            Some(s) => super::parse_vram(s)
                .map(|v| Some(ClassVram::Declared(v)))
                .map_err(|e| e.to_string()),
        }
    }
}

/// `"20s"`, `"2m"`, `"1h"`, `"500ms"`, `"1h30m"` or a plain number of seconds.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(v) = t.parse::<f64>() {
        return Duration::try_from_secs_f64(v).map_err(|_| format!("bad duration {s:?}"));
    }
    let mut total = 0f64;
    let mut rest = t;
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| format!("duration {s:?} needs a unit (ms, s, m, h)"))?;
        if n == 0 {
            return Err(format!("bad duration {s:?}"));
        }
        let v: f64 = rest[..n]
            .parse()
            .map_err(|_| format!("bad duration {s:?}"))?;
        rest = &rest[n..];
        let u = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mult = match &rest[..u] {
            "ms" => 0.001,
            "s" => 1.0,
            "m" | "min" => 60.0,
            "h" => 3600.0,
            other => return Err(format!("bad unit {other:?} in duration {s:?}")),
        };
        total += v * mult;
        rest = &rest[u..];
    }
    Duration::try_from_secs_f64(total).map_err(|_| format!("bad duration {s:?}"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NumOrStr {
    Num(f64),
    Str(String),
}

fn opt_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    use serde::de::Error;
    match NumOrStr::deserialize(d)? {
        NumOrStr::Num(v) => Duration::try_from_secs_f64(v)
            .map(Some)
            .map_err(|_| D::Error::custom(format!("{v} is not a valid duration"))),
        NumOrStr::Str(s) => parse_duration(&s).map(Some).map_err(D::Error::custom),
    }
}

fn idle_wait<'de, D: Deserializer<'de>>(d: D) -> Result<Option<IdleWait>, D::Error> {
    use serde::de::Error;
    match NumOrStr::deserialize(d)? {
        NumOrStr::Num(v) => Duration::try_from_secs_f64(v)
            .map(|d| Some(IdleWait::For(d)))
            .map_err(|_| D::Error::custom(format!("{v} is not a valid duration"))),
        NumOrStr::Str(s) => match s.trim() {
            "idle" => Ok(Some(IdleWait::Idle)),
            "gap" => Ok(Some(IdleWait::Gap)),
            "auto" => Ok(Some(IdleWait::Auto)),
            "none" | "no" => Ok(Some(IdleWait::For(Duration::ZERO))),
            other => parse_duration(other)
                .map(|d| Some(IdleWait::For(d)))
                .map_err(|e| {
                    D::Error::custom(format!("wait_for_llm_idle: {e} (or idle, gap, none)"))
                }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("20s").unwrap(), Duration::from_secs(20));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert!(parse_duration("20x").is_err());
        assert!(parse_duration("m").is_err());
        assert!(parse_duration("").is_err());
    }
}
