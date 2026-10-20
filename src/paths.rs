
use crate::config::server::PathMap;

/// Rewrites `path` using the longest matching `from` prefix. Matches only on path-segment
/// boundaries; separators in the remainder are kept as-is.
pub fn map_path(path: &str, maps: &[PathMap]) -> String {
    let best = maps
        .iter()
        .filter(|m| has_prefix(path, &m.from))
        .max_by_key(|m| m.from.trim_end_matches(['/', '\\']).len());
    match best {
        Some(m) => {
            let from = m.from.trim_end_matches(['/', '\\']);
            let rest = &path[from.len()..];
            let to = m.to.trim_end_matches(['/', '\\']);
            format!("{to}{rest}")
        }
        None => path.to_string(),
    }
}

/// True if `path` starts with `from` on a path-segment boundary.
pub fn has_prefix(path: &str, from: &str) -> bool {
    let from = from.trim_end_matches(['/', '\\']);
    if from.is_empty() {
        return false;
    }
    path.starts_with(from) && matches!(path[from.len()..].chars().next(), None | Some('/') | Some('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(from: &str, to: &str) -> PathMap {
        PathMap { from: from.into(), to: to.into() }
    }

    #[test]
    fn maps_longest_prefix_on_boundary() {
        let maps = [m("/media", "Z:"), m("/media/anime/", "Y:\\anime")];
        assert_eq!(map_path("/media/movies/a.mkv", &maps), "Z:/movies/a.mkv");
        assert_eq!(map_path("/media/anime/b.mkv", &maps), "Y:\\anime/b.mkv");
        assert_eq!(map_path("/mediaX/c.mkv", &maps), "/mediaX/c.mkv");
        assert_eq!(map_path("/media", &maps), "Z:");
    }
}
