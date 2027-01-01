// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use rustix::process::Pid;

use super::{Process, Table};

pub(super) fn started(lstart: &str) -> Option<String> {
    let mut fields = lstart.split_whitespace();
    fields.next()?;
    let name = fields.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|&month| month == name)?
        + 1;
    let day = fields.next()?.parse::<u8>().ok()?;
    let time = fields.next()?;
    let year = fields.next()?.parse::<u16>().ok()?;
    let mut clock = time.split(':');
    if !(1..=31).contains(&day)
        || time.len() != 8
        || clock.next()?.parse::<u8>().ok()? >= 24
        || clock.next()?.parse::<u8>().ok()? >= 60
        || clock.next()?.parse::<u8>().ok()? > 60
        || clock.next().is_some()
    {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}T{time}Z"))
}

pub(super) fn parse(text: &str, known: Option<&Table>) -> Option<Table> {
    let mut table = Table::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let id = words.next()?;
        if id == "0" {
            continue;
        }
        let id = Pid::from_raw(id.parse().ok()?)?;
        let (parent, group, previous) = if let Some(known) = known {
            let process = known.get(&id)?;
            let previous = (!process.started.is_empty()).then_some(process.started.as_str());
            (process.parent, None, previous)
        } else {
            (
                super::number(words.next()?)?,
                super::number(words.next()?)?,
                None,
            )
        };
        let state = words.next()?;
        let zombie = state.starts_with('Z');
        let time = words.by_ref().take(5).collect::<Vec<_>>().join(" ");
        if started(&time).is_none() {
            if zombie {
                continue;
            }
            return None;
        }
        table.insert(
            id,
            Process {
                parent,
                group,
                #[cfg(target_os = "linux")]
                session: None,
                #[cfg(target_os = "linux")]
                multithreaded: false,
                zombie: zombie || previous.is_some_and(|previous| previous != time),
                started: time,
                stopped: state.starts_with('T'),
                name: words.collect::<Vec<_>>().join(" "),
            },
        );
    }
    Some(table)
}
