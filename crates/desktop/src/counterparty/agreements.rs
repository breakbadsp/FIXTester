//! Resolve one editable agreement against the actual dictionaries of the recording.
use super::{Problem, Results, Severity, problem};
use crate::{Result, invalid};
use fixreagent::{Profile, Version};
use std::collections::BTreeSet;

#[derive(Debug, Default)]
pub(super) struct Agreements {
    tags: BTreeSet<u32>,
    values: BTreeSet<(u32, String)>,
    notes: BTreeSet<String>,
    pub redundant: Vec<String>,
}

fn standard(tag: u32) -> bool {
    Version::ALL
        .into_iter()
        .any(|v| Profile::standard(v).field(tag).is_some())
}

fn extensible(profile: &Profile, tag: u32) -> bool {
    tag != 35 && profile.field(tag).is_some_and(|d| !d.values.is_empty())
}

impl Agreements {
    pub fn for_suite(list: &str, profiles: &[Profile]) -> Result<Self> {
        Self::read(list, profiles, true)
    }

    pub fn parse(list: &str, profiles: &[Profile]) -> Result<Self> {
        Self::read(list, profiles, false)
    }

    fn read(list: &str, profiles: &[Profile], suite: bool) -> Result<Self> {
        let mut result = Self::default();
        if list.trim().is_empty() {
            return Ok(result);
        }
        for (index, item) in list.split(',').map(str::trim).enumerate() {
            if suite
                && item.parse::<u32>().is_ok_and(|tag| {
                    standard(tag) || profiles.iter().all(|p| p.field(tag).is_some())
                })
            {
                result.redundant.push(item.to_owned());
                continue;
            }
            result.add(item, profiles).map_err(|why| invalid(format!(
                "Allowed tags and values · entry {}. {why} Edit or remove this entry, or clear the list.",
                index + 1
            )))?;
        }
        Ok(result)
    }

    fn add(&mut self, item: &str, profiles: &[Profile]) -> std::result::Result<(), String> {
        let (key, value) = item
            .split_once('=')
            .map_or((item, None), |(k, v)| (k.trim(), Some(v.trim())));
        let (kind, number) = key
            .split_once(':')
            .map_or((None, key), |(k, n)| (Some(k), n));
        let tag = number
            .parse::<u32>()
            .ok()
            .filter(|&tag| tag > 0 && number.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(
                "Use a positive tag (9001), an enum value (447=N) or a message exception (D:109).",
            )?;
        let known = standard(tag);
        if let Some(kind) = kind {
            if value.is_some()
                || !kind.bytes().all(|b| b.is_ascii_alphanumeric())
                || !profiles
                    .iter()
                    .any(|p| p.dictionary().messages.contains_key(kind))
                || !(known || profiles.iter().any(|p| p.field(tag).is_some()))
            {
                return Err("Use MsgType:Tag for a known field and message, e.g. D:109. Enter custom tags as numbers.".into());
            }
            self.notes.insert(format!("{kind}:{tag}"));
        } else if let Some(value) = value {
            if value.is_empty()
                || !value.bytes().all(|b| b.is_ascii_graphic())
                || !profiles.iter().any(|p| extensible(p, tag))
            {
                return Err(format!(
                    "Tag {tag} needs an enumerated field and a nonempty code, e.g. 447=N. Put order values in Client tags."
                ));
            }
            self.values.insert((tag, value.into()));
        } else if known || profiles.iter().all(|p| p.field(tag).is_some()) {
            return Err(format!(
                "Tag {tag} already has a dictionary definition. Use MsgType:{tag} for a placement or version exception, e.g. D:{tag}."
            ));
        } else {
            self.tags.insert(tag);
        }
        Ok(())
    }

    pub fn infer(&mut self, tags: impl Iterator<Item = u32>, profiles: &[Profile]) {
        for tag in tags.collect::<BTreeSet<_>>() {
            if !standard(tag) && profiles.iter().any(|p| p.field(tag).is_none()) {
                self.tags.insert(tag);
            }
        }
    }

    pub fn apply(&self, mut profile: Profile) -> Result<Profile> {
        let values = self
            .values
            .iter()
            .filter(|(tag, _)| extensible(&profile, *tag))
            .collect::<Vec<_>>();
        if !values.is_empty() {
            profile = profile
                .derive(|dictionary| {
                    for (tag, value) in values {
                        if let Some(def) = dictionary.fields.get_mut(tag) {
                            def.values
                                .entry(value.clone())
                                .or_insert_with(|| "Agreed value".into());
                        }
                    }
                })
                .map_err(invalid)?;
        }
        let tags = self
            .tags
            .iter()
            .copied()
            .filter(|&t| profile.field(t).is_none())
            .collect::<Vec<_>>();
        profile.with_custom_tags(&tags).map_err(invalid)
    }

    pub fn list(&self) -> String {
        self.tags
            .iter()
            .map(u32::to_string)
            .chain(self.values.iter().map(|(t, v)| format!("{t}={v}")))
            .chain(self.notes.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn review(&self, mut results: Results) -> Results {
        if self.notes.is_empty() {
            return results;
        }
        for p in &mut results.problems {
            if let Some(item) = p.exception()
                && self.notes.contains(&item)
            {
                p.severity = Severity::Note;
                p.fix_first = false;
                p.title = format!("Agreed exception {item} · {}", p.title);
                p.fix = format!(
                    "Remove {item} and replay to restore the original finding. {}",
                    p.fix
                );
            }
        }
        results.problems.sort_by_key(|p| p.severity);
        results.summary = problem::summary(&results.problems, &results.rows);
        results
    }
}

impl Problem {
    pub fn exception(&self) -> Option<String> {
        if !matches!(
            self.rule.as_str(),
            "field.version" | "field.disallowed" | "field.venue"
        ) || self.kind.is_empty()
            || !self.kind.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        Some(format!("{}:{}", self.kind, self.tag?))
    }
}
