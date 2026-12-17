//! Порт серверного сопоставления путей (`server/internal/pathpolicy`).
//! Шаблоны: `*` — внутри одного сегмента пути, `**` — целый сегмент,
//! суффикс `/` означает «папка целиком и всё под ней».

pub(crate) fn matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let owned;
    let pattern = if pattern.ends_with('/') {
        owned = format!("{pattern}**");
        owned.as_str()
    } else {
        pattern
    };
    match_segments(
        &pattern.split('/').collect::<Vec<_>>(),
        &path.split('/').collect::<Vec<_>>(),
    )
}

pub(crate) fn matches_any(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| matches(pattern, path))
}

fn match_segments(pat: &[&str], name: &[&str]) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    if pat[0] == "**" {
        for index in 0..=name.len() {
            if match_segments(&pat[1..], &name[index..]) {
                return true;
            }
        }
        return false;
    }
    if name.is_empty() {
        return false;
    }
    if !match_segment(pat[0], name[0]) {
        return false;
    }
    match_segments(&pat[1..], &name[1..])
}

fn match_segment(pattern: &str, segment: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let segment: Vec<char> = segment.chars().collect();
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    let mut p = 0usize;
    let mut i = 0usize;
    while i < segment.len() {
        if p < pattern.len() && pattern[p] == segment[i] {
            p += 1;
            i += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = i;
        } else if let Some(star) = star {
            p = star + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(pattern: &str, path: &str, want: bool) {
        assert_eq!(matches(pattern, path), want, "Match({pattern:?}, {path:?})");
    }

    #[test]
    fn mirrors_server_pathpolicy_cases() {
        case("options.txt", "options.txt", true);
        case("options.txt", "config/options.txt", false);
        case("config/", "config/foo.json", true);
        case("config/", "config", true);
        case("config/", "configs/foo", false);
        case("config/**", "config/a/b/c.json", true);
        case("saves/**", "saves", true);
        case("screenshots/*.png", "screenshots/a.png", true);
        case("screenshots/*.png", "screenshots/sub/a.png", false);
        case("**/*.log", "logs/latest.log", true);
        case("**/*.log", "a/b/c.log", true);
        case("**/mymods/**", "x/mymods/y.jar", true);
        case("config/anticheat/**", "config/anticheat/rules.toml", true);
        case("config/anticheat/**", "config/other.toml", false);
    }

    #[test]
    fn exclusion_specifics() {
        case("mods/.index/", "mods/.index/cache.bin", true);
        case("mods/.index/", "mods/other.jar", false);
        case("tech/", "tech/sub/nested/file", true);
        case("tech/", "technology/a", false);
        case("mods/.index", "mods/.index/cache.bin", false);
        case("*.json", "pack.json", true);
        case("*.json", "config/pack.json", false);
    }

    #[test]
    fn empty_and_whitespace_patterns_never_match() {
        case("", "anything", false);
        case("   ", "anything", false);
        assert!(!matches_any("anything", &[]));
    }
}
