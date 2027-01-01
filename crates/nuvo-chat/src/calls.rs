// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Past tool calls, as the next provider takes them. Each one has its own rules for ids and names,
//! and refuses the whole chat for one that another model wrote differently.

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::{
    config::{Format, Provider},
    store::Item,
};

const MAX_NAME: usize = 64;

/// Gives every call of a saved chat a number of its own, and says which there are. Until 0.2.4 a
/// server that counts anew in each answer left the same one twice, and an app shows one of them.
pub(crate) fn numbered(items: &mut [Item]) -> HashSet<String> {
    let mut numbers = HashSet::new();
    let mut times: HashMap<String, usize> = HashMap::new();
    // The results come in the order of the calls.
    let mut open = Vec::new();
    for item in items {
        match item {
            Item::Assistant {
                calls, reasoning, ..
            } => {
                for call in calls {
                    let old = call.id.clone();
                    while !numbers.insert(call.id.clone()) {
                        let time = times.entry(old.clone()).or_insert(1);
                        *time += 1;
                        call.id = format!("{old}_{time}");
                        // Claude's thoughts are sealed together with the numbers.
                        reasoning.take_if(|thoughts| thoughts.messages_prefix.is_some());
                    }
                    open.push((old, call.id.clone()));
                }
            }
            Item::Result { id, .. } => {
                if let Some(at) = open.iter().position(|(old, _)| old == id) {
                    *id = open.remove(at).1;
                }
            }
            _ => {}
        }
    }
    numbers
}

fn letters(word: &str) -> bool {
    word.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn name_fits(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len()) && letters(name)
}

fn id_fits(provider: &Provider, id: &str) -> bool {
    match provider.format {
        Format::Messages => (1..=64).contains(&id.len()) && letters(id),
        Format::Responses => (1..=64).contains(&id.len()),
        Format::ChatCompletions => {
            let model = provider.model.to_ascii_lowercase();
            if ["stral", "xtral"].iter().any(|name| model.contains(name)) {
                id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            } else {
                (1..=40).contains(&id.len())
            }
        }
    }
}

/// Nine letters and digits, which everyone takes. The same call always gets the same ones.
fn other_id(at: usize, id: &str) -> String {
    let hash = Sha256::digest(format!("{at} {id}"));
    hash.iter()
        .take(9)
        .map(|byte| char::from_digit(u32::from(byte % 36), 36).unwrap_or('0'))
        .collect()
}

fn other_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if letters(c.encode_utf8(&mut [0; 4])) {
                c
            } else {
                '_'
            }
        })
        .take(MAX_NAME)
        .collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

pub fn fitting(provider: &Provider, items: &[Item]) -> Vec<Item> {
    // Who writes the same id twice also takes it twice, and Kimi reads its own ids.
    let once = provider.format != Format::ChatCompletions;
    let mut seen = HashSet::new();
    let mut open: Vec<(String, String)> = Vec::new();
    let mut at = 0;
    let mut items = items.to_vec();
    for item in &mut items {
        match item {
            Item::Assistant {
                calls, reasoning, ..
            } => {
                for call in calls {
                    at += 1;
                    let id = call.id.clone();
                    let odd_id = !id_fits(provider, &id) || (!seen.insert(id.clone()) && once);
                    let odd_name = !name_fits(&call.name);
                    if odd_id {
                        call.id = other_id(at, &id);
                    }
                    if odd_name {
                        call.name = other_name(&call.name);
                    }
                    if (odd_id || odd_name) && provider.format == Format::Messages {
                        // These blocks hold the call itself, under its old id and name.
                        *reasoning = None;
                    }
                    open.push((id, call.id.clone()));
                }
            }
            Item::Result { id, .. } => {
                if let Some(at) = open.iter().position(|(old, _)| old == id) {
                    *id = open.remove(at).1;
                }
            }
            _ => {}
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Call;

    fn provider(format: &str, model: &str) -> Provider {
        let address = Some("http://127.0.0.1:1".into());
        Provider::new(address, None, Some(format.into()), Some(model.into()), None).unwrap()
    }

    fn chat(calls: &[(&str, &str)]) -> Vec<Item> {
        calls
            .iter()
            .flat_map(|(id, name)| {
                let call = Call {
                    id: (*id).into(),
                    name: (*name).into(),
                    arguments: "{}".into(),
                };
                let answer = Item::Assistant {
                    text: String::new(),
                    calls: vec![call],
                    reasoning: None,
                };
                let result = Item::Result {
                    id: (*id).into(),
                    text: String::new(),
                    ok: true,
                    picture: None,
                };
                [answer, result]
            })
            .collect()
    }

    /// The ids of calls, each with its result's, and the names.
    fn read(items: &[Item]) -> Vec<(String, String)> {
        items
            .chunks(2)
            .map(|pair| match pair {
                [Item::Assistant { calls, .. }, Item::Result { id, .. }] => {
                    assert_eq!(calls[0].id, *id);
                    (id.clone(), calls[0].name.clone())
                }
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn each_provider_gets_ids_and_names_it_takes() {
        // Kimi repeats an id in a later turn; Claude wants each one once.
        let kimi = chat(&[("functions.read:0", "read"), ("functions.read:0", "read")]);
        let claude = provider("messages", "claude-haiku-5-5");
        let ids = read(&fitting(&claude, &kimi));
        assert_ne!(ids[0].0, ids[1].0);
        assert!(ids.iter().all(|(id, _)| id_fits(&claude, id)), "{ids:?}");
        // The same request again is the same, or no provider could keep it.
        assert_eq!(read(&fitting(&claude, &kimi)), ids);
        let own = provider("chat_completions", "Kimi-K3.1-Pro");
        assert_eq!(fitting(&own, &kimi), kimi);

        let openai = chat(&[("call_0123456789abcdef01234567", "read")]);
        let mistral = provider("chat_completions", "mistral-large-4");
        let ids = read(&fitting(&mistral, &openai));
        assert!(ids[0].0.len() == 9 && ids[0].0.bytes().all(|b| b.is_ascii_alphanumeric()));
        for other in [&claude, &own, &provider("responses", "gpt-6-luna")] {
            assert_eq!(fitting(other, &openai), openai);
        }

        let odd = chat(&[("c1", "read<|channel|>commentary"), ("c2", "")]);
        let names = read(&fitting(&own, &odd));
        assert_eq!(names[0], ("c1".into(), "read__channel__commentary".into()));
        assert_eq!(names[1], ("c2".into(), "unknown".into()));
    }
}
