// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{self, Read},
    iter::once,
    process::ExitCode,
};

const MAX_INPUT: u64 = 1 << 20;
const UNMEASURED: &str =
    "None of your connected models is measured for this job. Pick one by hand.";

pub(super) const HELP: &str = "\
Usage: nuvo choose

Picks the best-priced connected model for a Cortex job. The caller writes one JSON object to
standard input: the job, the connected models and the measured numbers in the field `table`.
Close the input after the request.
NUVO writes one JSON object with the choice to standard output, and takes no other word.";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    version: Value,
    job: String,
    models: Vec<Connected>,
    current: Option<Connected>,
    #[serde(default, deserialize_with = "read_table")]
    table: Option<Value>,
}

fn read_table<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(input).map(Some)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connected {
    provider_id: String,
    id: String,
    name: Option<String>,
    size: Option<u32>,
}
#[derive(Deserialize)]
struct Row {
    model: String,
    #[serde(default)]
    also: Vec<String>,
    price: f64,
    quality: Option<f64>,
    size: Option<u32>,
    effort: Option<String>,
    failed: Option<String>,
}

#[derive(Deserialize)]
struct Job {
    scale: f64,
    margin: f64,
    unit: String,
    models: Vec<Row>,
}

type Candidate<'a> = (usize, &'a Row);
// Read a choice request and explain any refusal in one sentence.
pub fn dispatch() -> ExitCode {
    let mut bytes = Vec::new();
    let read = io::stdin().take(MAX_INPUT + 1).read_to_end(&mut bytes);
    if read.is_err() {
        return bad("Input is not the expected JSON.");
    }
    if bytes.len() as u64 > MAX_INPUT {
        return bad("Input is longer than 1 MiB.");
    }
    let request = match serde_json::from_slice::<Request>(&bytes) {
        Ok(request) => request,
        Err(_) => return bad("Input is not the expected JSON."),
    };
    if request.version != 1
        || !["embedding", "enrichment", "reranking"].contains(&request.job.as_str())
    {
        return bad("This NUVO does not know that version or job.");
    }
    if request.table.is_none() {
        return bad("The question brings no measured numbers. Put them into the field `table`.");
    }
    match answer(request) {
        Ok(reply) => {
            println!("{reply}");
            ExitCode::SUCCESS
        }
        Err(()) => bad("The measured numbers in `table` cannot be read."),
    }
}

fn bad(message: &str) -> ExitCode {
    eprintln!("{message}");
    ExitCode::from(2)
}

// Choose the cheapest passing model within the job's quality margin.
fn answer(request: Request) -> Result<Value, ()> {
    let table = request.table.as_ref().ok_or(())?;
    if table["version"] != 1 {
        return Err(());
    }
    table["day"].as_str().ok_or(())?;
    let jobs = table["jobs"].as_object().ok_or(())?;
    let mut selected_job = None;
    for name in ["embedding", "enrichment", "reranking"] {
        if let Some(value) = jobs.get(name) {
            let job: Job = serde_json::from_value(value.clone()).map_err(|_| ())?;
            if !job.scale.is_finite()
                || job.scale <= 0.0
                || !job.margin.is_finite()
                || job.margin < 0.0
                || job.models.iter().any(|r| {
                    !r.price.is_finite()
                        || r.price < 0.0
                        || r.quality
                            .is_some_and(|q| !q.is_finite() || q < 0.0 || q > job.scale)
                        || r.quality.is_some() == r.failed.is_some()
                })
            {
                return Err(());
            }
            if name == request.job {
                selected_job = Some(job);
            }
        }
    }
    let Job {
        scale,
        margin,
        unit,
        models: rows,
    } = selected_job.ok_or(())?;
    let mut candidates = Vec::new();
    for (i, model) in request.models.iter().enumerate() {
        candidates.extend(
            rows_for_name(model.name.as_deref().unwrap_or(&model.id), &rows)
                .into_iter()
                .filter(|r| r.quality.is_some())
                .map(|row| (i, row)),
        );
    }
    let distinct: HashSet<_> = candidates.iter().map(|c| c.1.model.as_str()).collect();
    let selected = pick(&candidates, margin, &request.job);
    let models = request
        .models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            model_reply(
                m,
                &rows,
                margin,
                &request.job,
                selected.filter(|c| c.0 == i).map(|c| c.1),
            )
        })
        .collect::<Vec<_>>();
    let best_quality = candidates
        .iter()
        .filter_map(|c| c.1.quality)
        .reduce(f64::max);
    let best = best_quality.and_then(|q| {
        candidates
            .iter()
            .filter(|c| c.1.quality == Some(q))
            .min_by(|a, b| {
                a.1.price
                    .total_cmp(&b.1.price)
                    .then(a.1.model.cmp(&b.1.model))
            })
            .map(|c| c.1)
    });
    let why = match selected {
        None => UNMEASURED.to_owned(),
        Some((_, row))
            if request.job == "embedding"
                && row.quality != best_quality
                && candidates.iter().any(|c| {
                    c.1.model == row.model
                        && c.1.quality == best_quality
                        && c.1.price == row.price
                        && row.size < c.1.size
                }) =>
        {
            format!(
                "The smaller size of your best measured model; it loses {:.2} of {} points.",
                best_quality.ok_or(())? - row.quality.ok_or(())?,
                scale
            )
        }
        Some(_) if distinct.len() == 1 => "Your only measured model for this job.".into(),
        Some((_, row)) if row.quality == best_quality => {
            format!("The best of your {} measured models.", distinct.len())
        }
        Some((_, row)) => {
            let best = best.ok_or(())?;
            // To the cent: 0.70 against 0.40 is 1.75, also in binary numbers.
            let ratio = (best.price / row.price * 100.0).round() / 100.0;
            let cost = if row.price == 0.0 {
                "is not free".into()
            } else if ratio >= 1.75 && ratio < u64::MAX as f64 {
                format!("costs about {:.0} times as much", ratio.round())
            } else {
                "costs more".into()
            };
            format!(
                "Loses {:.2} of {} points against {}, which {}.",
                best_quality.ok_or(())? - row.quality.ok_or(())?,
                scale,
                best.model,
                cost
            )
        }
    };
    let mut reply = json!({
        "version": 1, "job": request.job,
        "state": if selected.is_some() { "chosen" } else { "not_measured" },
        "why": why, "models": models,
        "measured": {
            "day": table["day"],
            "qualityUnit": format!("points of {scale}"),
            "priceUnit": format!("US$ per {unit}"),
            "priceFrom": "public prices of Microsoft Foundry and Amazon Bedrock",
        },
    });
    if let Some((input, row)) = selected {
        let model = &request.models[input];
        let mut choice = json!({"providerId": model.provider_id, "id": model.id,
            "size": row.size, "effort": &row.effort});
        if let Some(object) = choice.as_object_mut() {
            object.retain(|_, v| !v.is_null());
        }
        reply["choice"] = choice;
        if request.job == "embedding" {
            let rebuild = request.current.as_ref().is_some_and(|current| {
                !rows_for_name(current.name.as_deref().unwrap_or(&current.id), &rows)
                    .iter()
                    .any(|r| r.model == row.model)
                    || current.size != row.size
            });
            reply["rebuild"] = json!(rebuild);
        }
    }
    Ok(reply)
}

fn model_reply<'a>(
    model: &Connected,
    table: &'a [Row],
    margin: f64,
    name: &str,
    selected: Option<&'a Row>,
) -> Value {
    let rows = rows_for_name(model.name.as_deref().unwrap_or(&model.id), table);
    let options: Vec<_> = rows
        .iter()
        .filter(|r| r.quality.is_some())
        .map(|r| (0, *r))
        .collect();
    let row = selected.or_else(|| {
        pick(&options, margin, name)
            .map(|c| c.1)
            .or_else(|| rows.iter().find(|r| r.failed.is_some()).copied())
    });
    let mut reply = json!({
        "providerId": model.provider_id, "id": model.id,
        "state": row.map_or("not_measured", |r| if r.quality.is_some() { "measured" } else { "failed" }),
        "quality": row.and_then(|r| r.quality), "price": row.map(|r| r.price),
        "why": row.filter(|r| r.quality.is_none()).and_then(|r| r.failed.as_ref()),
    });
    if let Some(object) = reply.as_object_mut() {
        object.retain(|_, value| !value.is_null());
    }
    reply
}

fn rows_for_name<'a>(name: &str, rows: &'a [Row]) -> Vec<&'a Row> {
    rows.iter()
        .filter(|r| once(&r.model).chain(&r.also).any(|a| name_matches(name, a)))
        .collect()
}

fn name_matches(name: &str, alias: &str) -> bool {
    if name.eq_ignore_ascii_case(alias) {
        return true;
    }
    let Some(date) = name.get(alias.len()..) else {
        return false;
    };
    name.get(..alias.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(alias))
        && date.len() == 11
        && date.bytes().enumerate().all(|(i, b)| {
            [0, 5, 8].contains(&i) == (b == b'-') && ([0, 5, 8].contains(&i) || b.is_ascii_digit())
        })
}

fn pick<'a>(candidates: &[Candidate<'a>], margin: f64, name: &str) -> Option<Candidate<'a>> {
    let best = candidates
        .iter()
        .filter_map(|c| c.1.quality)
        .reduce(f64::max)?;
    let eligible: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|c| {
            c.1.quality.is_some_and(|q| {
                if margin == 0.0 {
                    q == best
                } else {
                    best - q <= margin + 1e-9
                }
            })
        })
        .collect();
    let winner = eligible.iter().copied().min_by(|a, b| {
        a.1.price
            .total_cmp(&b.1.price)
            .then_with(|| {
                b.1.quality
                    .zip(a.1.quality)
                    .map_or(std::cmp::Ordering::Equal, |(b, a)| b.total_cmp(&a))
            })
            .then(a.0.cmp(&b.0))
    })?;
    if name != "embedding" {
        return Some(winner);
    }
    eligible
        .into_iter()
        .filter(|c| c.1.model == winner.1.model && c.1.price == winner.1.price)
        .min_by(|a, b| a.1.size.cmp(&b.1.size).then(a.0.cmp(&b.0)))
}
