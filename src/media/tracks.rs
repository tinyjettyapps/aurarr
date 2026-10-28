//! Audio and subtitle selection from language rules.
use std::collections::HashSet;

use super::probe::StreamInfo;
use crate::config::Profile;
use crate::config::profile::AudioRules;
use crate::lang::{LanguageTable, normalize_tag};

pub fn is_original(token: &str) -> bool {
    token.trim().eq_ignore_ascii_case("original")
}

pub fn uses_original(keep: &[String]) -> bool {
    keep.iter().any(|t| is_original(t))
}

/// True when audio may only change once the arr's original language matches a track.
/// Rules that keep everything never change audio, so they are never gated.
pub fn audio_gated(rules: &AudioRules) -> bool {
    let keeps_all = rules.keep.iter().any(|t| t.trim() == "*") && rules.drop.is_empty() && rules.keep_untagged;
    uses_original(&rules.keep) || (rules.require_original && !keeps_all)
}

/// Audio tracks to keep. When gated (see `audio_gated`), audio is only changed if the original
/// language is known and matches at least one track; otherwise every track is kept.
pub fn select_audio(
    audio: &[&StreamInfo],
    profile: &Profile,
    langs: &LanguageTable,
    original: Option<&HashSet<String>>,
    summary: &mut Vec<String>,
) -> HashSet<u32> {
    let all: HashSet<u32> = audio.iter().map(|a| a.index).collect();
    let rules = &profile.audio;
    if audio_gated(rules) {
        let matched = original.is_some_and(|codes| {
            audio.iter().any(|a| normalize_tag(a.language.as_deref()).is_some_and(|l| codes.contains(&l)))
        });
        if !matched {
            summary.push("audio untouched: original language unknown or not present".into());
            return all;
        }
    }
    let r = Rules { keep: &rules.keep, drop: &rules.drop, keep_untagged: rules.keep_untagged, keep_forced: false };
    let kept = select(audio, &r, langs, original);
    if kept.is_empty() && !audio.is_empty() {
        summary.push("audio untouched: rules would remove every audio track".into());
        return all;
    }
    kept
}

/// Subtitle tracks to keep. When "original" is requested and the original language is unknown,
/// every subtitle is kept.
pub fn select_subtitles(
    subs: &[&StreamInfo],
    profile: &Profile,
    langs: &LanguageTable,
    original: Option<&HashSet<String>>,
    summary: &mut Vec<String>,
) -> HashSet<u32> {
    let r = &profile.subtitles;
    if uses_original(&r.keep) && original.is_none() {
        if !subs.is_empty() {
            summary.push("subtitles untouched: original language unknown".into());
        }
        return subs.iter().map(|s| s.index).collect();
    }
    let rules = Rules { keep: &r.keep, drop: &r.drop, keep_untagged: r.keep_untagged, keep_forced: r.keep_forced };
    select(subs, &rules, langs, original)
}

struct Rules<'a> {
    keep: &'a [String],
    drop: &'a [String],
    keep_untagged: bool,
    keep_forced: bool,
}

/// Applies keep/drop lists. Tracks in the original language are never dropped when "original"
/// is in `keep`, even if `drop` lists that language.
fn select(tracks: &[&StreamInfo], rules: &Rules, langs: &LanguageTable, original: Option<&HashSet<String>>) -> HashSet<u32> {
    let original = original.cloned().unwrap_or_default();
    let codes = |tokens: &[String]| -> (bool, HashSet<String>) {
        let mut wildcard = false;
        let mut set = HashSet::new();
        for t in tokens {
            match t.trim().to_lowercase().as_str() {
                "*" => wildcard = true,
                "original" => set.extend(original.iter().cloned()),
                other => set.extend(langs.codes_for(other)),
            }
        }
        (wildcard, set)
    };
    let (keep_all, keep) = codes(rules.keep);
    let (_, mut drop) = codes(rules.drop);
    if uses_original(rules.keep) {
        drop.retain(|c| !original.contains(c));
    }
    tracks
        .iter()
        .filter(|t| {
            if rules.keep_forced && t.forced {
                return true;
            }
            match normalize_tag(t.language.as_deref()) {
                None => rules.keep_untagged,
                Some(l) => (keep_all || keep.contains(&l)) && !drop.contains(&l),
            }
        })
        .map(|t| t.index)
        .collect()
}
