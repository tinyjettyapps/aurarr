use std::collections::{HashMap, HashSet};

/// Language names as reported by Radarr/Sonarr mapped to ISO 639-1 / 639-2 (B and T) codes
/// plus common variants seen in media files.
const BUILTIN: &[(&str, &[&str])] = &[
    ("English", &["en", "eng"]),
    ("French", &["fr", "fre", "fra"]),
    ("Spanish", &["es", "spa"]),
    ("Spanish (Latino)", &["es", "spa"]),
    ("German", &["de", "ger", "deu"]),
    ("Italian", &["it", "ita"]),
    ("Danish", &["da", "dan"]),
    ("Dutch", &["nl", "dut", "nld"]),
    ("Flemish", &["nl", "dut", "nld"]),
    ("Japanese", &["ja", "jpn"]),
    ("Icelandic", &["is", "ice", "isl"]),
    ("Chinese", &["zh", "chi", "zho", "cmn", "yue", "cn"]),
    ("Russian", &["ru", "rus"]),
    ("Polish", &["pl", "pol"]),
    ("Vietnamese", &["vi", "vie"]),
    ("Swedish", &["sv", "swe"]),
    ("Norwegian", &["no", "nor", "nb", "nob", "nn", "nno"]),
    ("Finnish", &["fi", "fin"]),
    ("Turkish", &["tr", "tur"]),
    ("Portuguese", &["pt", "por"]),
    ("Portuguese (Brazil)", &["pt", "por"]),
    ("Greek", &["el", "gre", "ell"]),
    ("Korean", &["ko", "kor"]),
    ("Hungarian", &["hu", "hun"]),
    ("Hebrew", &["he", "heb"]),
    ("Lithuanian", &["lt", "lit"]),
    ("Czech", &["cs", "cze", "ces"]),
    ("Hindi", &["hi", "hin"]),
    ("Romanian", &["ro", "rum", "ron"]),
    ("Thai", &["th", "tha"]),
    ("Bulgarian", &["bg", "bul"]),
    ("Arabic", &["ar", "ara"]),
    ("Ukrainian", &["uk", "ukr"]),
    ("Persian", &["fa", "per", "fas"]),
    ("Bengali", &["bn", "ben"]),
    ("Slovak", &["sk", "slo", "slk"]),
    ("Latvian", &["lv", "lav"]),
    ("Catalan", &["ca", "cat"]),
    ("Croatian", &["hr", "hrv"]),
    ("Serbian", &["sr", "srp"]),
    ("Bosnian", &["bs", "bos"]),
    ("Estonian", &["et", "est"]),
    ("Tamil", &["ta", "tam"]),
    ("Indonesian", &["id", "ind"]),
    ("Telugu", &["te", "tel"]),
    ("Macedonian", &["mk", "mac", "mkd"]),
    ("Slovenian", &["sl", "slv"]),
    ("Malayalam", &["ml", "mal"]),
    ("Kannada", &["kn", "kan"]),
    ("Albanian", &["sq", "alb", "sqi"]),
    ("Afrikaans", &["af", "afr"]),
    ("Marathi", &["mr", "mar"]),
    ("Tagalog", &["tl", "tgl", "fil"]),
    ("Urdu", &["ur", "urd"]),
    ("Romansh", &["rm", "roh"]),
    ("Mongolian", &["mn", "mon"]),
    ("Georgian", &["ka", "geo", "kat"]),
    ("Malay", &["ms", "may", "msa"]),
    ("Irish", &["ga", "gle"]),
    ("Azerbaijani", &["az", "aze"]),
    ("Uzbek", &["uz", "uzb"]),
];

/// Resolves language names and codes to the set of codes that may appear in a file.
#[derive(Debug, Clone)]
pub struct LanguageTable {
    by_name: HashMap<String, HashSet<String>>,
}

impl LanguageTable {
    /// Builds the table from built-ins, then applies config overrides (which replace a name's codes).
    pub fn new(overrides: &HashMap<String, Vec<String>>) -> Self {
        let mut by_name: HashMap<String, HashSet<String>> = HashMap::new();
        for (name, codes) in BUILTIN {
            by_name.insert(name.to_lowercase(), codes.iter().map(|c| c.to_string()).collect());
        }
        for (name, codes) in overrides {
            by_name.insert(name.to_lowercase(), codes.iter().map(|c| c.to_lowercase()).collect());
        }
        Self { by_name }
    }

    /// Returns every code a token (a language name or any code) can match.
    /// Unknown tokens resolve to themselves so raw codes keep working.
    pub fn codes_for(&self, token: &str) -> HashSet<String> {
        let token = token.trim().to_lowercase();
        if let Some(codes) = self.by_name.get(&token) {
            return codes.clone();
        }
        // A code can belong to several names (built-in Chinese and a custom Cantonese both list
        // "chi"); the union keeps the answer independent of hash order.
        let mut all: HashSet<String> = self.by_name.values().filter(|codes| codes.contains(&token)).flatten().cloned().collect();
        all.insert(token);
        all
    }
}

/// Normalizes a stream language tag. Returns None for untagged tracks.
pub fn normalize_tag(tag: Option<&str>) -> Option<String> {
    let tag = tag?.trim().to_lowercase();
    let primary = tag.split(['-', '_']).next().unwrap_or_default().to_string();
    match primary.as_str() {
        "" | "und" | "unk" | "unknown" | "zxx" | "mis" | "mul" => None,
        _ => Some(primary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_and_codes_resolve_to_same_set() {
        let t = LanguageTable::new(&HashMap::new());
        assert_eq!(t.codes_for("German"), t.codes_for("deu"));
        assert!(t.codes_for("ger").contains("de"));
        assert!(t.codes_for("japanese").contains("jpn"));
    }

    #[test]
    fn unknown_token_resolves_to_itself() {
        let t = LanguageTable::new(&HashMap::new());
        assert_eq!(t.codes_for("xyz"), HashSet::from(["xyz".to_string()]));
    }

    #[test]
    fn overrides_replace_codes() {
        let o = HashMap::from([("Chinese".to_string(), vec!["CHI".to_string()])]);
        let t = LanguageTable::new(&o);
        assert_eq!(t.codes_for("Chinese"), HashSet::from(["chi".to_string()]));
    }

    #[test]
    fn shared_code_resolves_to_union() {
        let o = HashMap::from([("Cantonese".to_string(), vec!["yue".to_string(), "chi".to_string()])]);
        let t = LanguageTable::new(&o);
        let codes = t.codes_for("chi");
        assert!(codes.contains("yue") && codes.contains("zho") && codes.contains("cmn"));
    }

    #[test]
    fn normalize_handles_untagged_and_regions() {
        assert_eq!(normalize_tag(None), None);
        assert_eq!(normalize_tag(Some("und")), None);
        assert_eq!(normalize_tag(Some("en-US")), Some("en".into()));
        assert_eq!(normalize_tag(Some("JPN")), Some("jpn".into()));
    }
}
