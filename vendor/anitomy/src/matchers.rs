//! Hand-written matchers for the token patterns the parser used to express
//! as regular expressions. Every pattern is deterministic: no alternative
//! after a failed step can succeed, so each matcher is a single forward scan.
//! Digits are ASCII only.

/// Takes `min..=max` ASCII digits at `*i` and advances past them.
fn digits<'a>(s: &'a str, i: &mut usize, min: usize, max: usize) -> Option<&'a str> {
    let count = s.as_bytes()[*i..]
        .iter()
        .take(max)
        .take_while(|b| b.is_ascii_digit())
        .count();
    if count < min {
        return None;
    }
    let out = &s[*i..*i + count];
    *i += count;
    Some(out)
}

fn eat(bytes: &[u8], i: &mut usize, byte: u8) -> bool {
    let hit = bytes.get(*i) == Some(&byte);
    if hit {
        *i += 1;
    }
    hit
}

/// `^\d{3,4}(?:[ip]|[xX×]\d{3,4}[ip]?)$`, e.g. `1080p`, `1920x1080`.
pub(crate) fn is_video_resolution(s: &str) -> bool {
    let mut i = 0;
    if digits(s, &mut i, 3, 4).is_none() {
        return false;
    }
    let mut rest = s[i..].chars();
    match rest.next() {
        Some('i' | 'p') => rest.next().is_none(),
        Some('x' | 'X' | '×') => {
            let rest = rest.as_str();
            let mut j = 0;
            digits(rest, &mut j, 3, 4).is_some() && matches!(&rest[j..], "" | "i" | "p")
        }
        _ => false,
    }
}

/// `^(?:E|[Ee][Pp]|Eps)(\d{1,4}(?:\.5)?)(?:[vV](\d))?$`: the number (with an
/// optional `.5`) and the release version, e.g. `Ep05v2`.
pub(crate) fn episode_prefix(s: &str) -> Option<(&str, Option<&str>)> {
    let bytes = s.as_bytes();
    let prefixes: [(bool, usize); 3] = [
        (bytes.starts_with(b"E"), 1),
        (
            matches!(bytes.first(), Some(b'E' | b'e')) && matches!(bytes.get(1), Some(b'P' | b'p')),
            2,
        ),
        (bytes.starts_with(b"Eps"), 3),
    ];
    prefixes
        .into_iter()
        .filter(|(present, _)| *present)
        .find_map(|(_, len)| episode_after_prefix(s, len))
}

fn episode_after_prefix(s: &str, start: usize) -> Option<(&str, Option<&str>)> {
    let bytes = s.as_bytes();
    let mut i = start;
    digits(s, &mut i, 1, 4)?;
    if bytes[i..].starts_with(b".5") {
        i += 2;
    }
    let number = &s[start..i];
    let mut version = None;
    if matches!(bytes.get(i), Some(b'v' | b'V')) {
        i += 1;
        version = Some(digits(s, &mut i, 1, 1)?);
    }
    (i == bytes.len()).then_some((number, version))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SeasonEpisode<'a> {
    pub season: &'a str,
    pub season_end: Option<&'a str>,
    pub episode: &'a str,
    pub episode_end: Option<&'a str>,
    pub version: Option<&'a str>,
}

/// `[ ._-x]` as written in the original pattern: a space, `.`, and the
/// range `_` through `x`.
fn is_separator(b: u8) -> bool {
    b == b' ' || b == b'.' || (b'_'..=b'x').contains(&b)
}

/// `^S?(\d{1,2})(?:-S?(\d{1,2}))?(?:x|[ ._-x]?EP?)(\d{1,4})(?:-(?:EP?)?(\d{1,4}))?(?:[vV](\d))?$`,
/// e.g. `S01E03`, `2x01`, `S01-02xE001-150`.
pub(crate) fn season_and_episode(s: &str) -> Option<SeasonEpisode<'_>> {
    let bytes = s.as_bytes();
    let mut i = 0;
    eat(bytes, &mut i, b'S');
    let season = digits(s, &mut i, 1, 2)?;
    let mut season_end = None;
    if eat(bytes, &mut i, b'-') {
        eat(bytes, &mut i, b'S');
        season_end = Some(digits(s, &mut i, 1, 2)?);
    }

    if bytes.get(i) == Some(&b'x') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
    } else {
        if bytes.get(i).copied().is_some_and(is_separator) && bytes.get(i + 1) == Some(&b'E') {
            i += 1;
        }
        if !eat(bytes, &mut i, b'E') {
            return None;
        }
        eat(bytes, &mut i, b'P');
    }

    let episode = digits(s, &mut i, 1, 4)?;
    let mut episode_end = None;
    if eat(bytes, &mut i, b'-') {
        if eat(bytes, &mut i, b'E') {
            eat(bytes, &mut i, b'P');
        }
        episode_end = Some(digits(s, &mut i, 1, 4)?);
    }
    let mut version = None;
    if matches!(bytes.get(i), Some(b'v' | b'V')) {
        i += 1;
        version = Some(digits(s, &mut i, 1, 1)?);
    }
    (i == bytes.len()).then_some(SeasonEpisode {
        season,
        season_end,
        episode,
        episode_end,
        version,
    })
}

/// `[#＃](\d{1,4})(?:[-~&+](\d{1,4}))?(?:[vV](\d))?` anywhere in `s`: the
/// first number, the range end and the release version, e.g. `#02-03v2`.
pub(crate) fn number_sign_episode(s: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    let bytes = s.as_bytes();
    for (start, sign) in s.char_indices().filter(|(_, c)| matches!(c, '#' | '＃')) {
        let mut i = start + sign.len_utf8();
        let Some(first) = digits(s, &mut i, 1, 4) else {
            continue;
        };
        let mut second = None;
        if matches!(bytes.get(i), Some(b'-' | b'~' | b'&' | b'+')) {
            let mut j = i + 1;
            if let Some(end) = digits(s, &mut j, 1, 4) {
                second = Some(end);
                i = j;
            }
        }
        let mut version = None;
        if matches!(bytes.get(i), Some(b'v' | b'V')) {
            let mut j = i + 1;
            version = digits(s, &mut j, 1, 1);
        }
        return Some((first, second, version));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_resolution_accepts_p_i_and_dimension_forms() {
        for ok in [
            "720p",
            "1080p",
            "480i",
            "1920x1080",
            "1280X720",
            "1920×1080p",
            "640x480i",
        ] {
            assert!(is_video_resolution(ok), "{ok}");
        }
    }

    #[test]
    fn video_resolution_rejects_bare_short_long_and_malformed() {
        for bad in [
            "",
            "1080",
            "72p",
            "10800p",
            "1080P",
            "1920x",
            "1920x10",
            "1920x1080pp",
            "x1080",
            "1080px",
        ] {
            assert!(!is_video_resolution(bad), "{bad}");
        }
    }

    #[test]
    fn episode_prefix_reads_number_half_and_version() {
        assert_eq!(episode_prefix("E05"), Some(("05", None)));
        assert_eq!(episode_prefix("EP05"), Some(("05", None)));
        assert_eq!(episode_prefix("ep5"), Some(("5", None)));
        assert_eq!(episode_prefix("Eps12"), Some(("12", None)));
        assert_eq!(episode_prefix("E07.5v2"), Some(("07.5", Some("2"))));
        assert_eq!(episode_prefix("Ep1234V3"), Some(("1234", Some("3"))));
    }

    #[test]
    fn episode_prefix_rejects_malformed_and_lowercase_bare_e() {
        for bad in [
            "", "E", "e05", "E12345", "E05.6", "E05v", "E05v22", "EPS05", "Ep", "E05x", "E.5",
        ] {
            assert_eq!(episode_prefix(bad), None, "{bad}");
        }
    }

    #[test]
    fn season_and_episode_reads_every_form() {
        let se = |season, season_end, episode, episode_end, version| SeasonEpisode {
            season,
            season_end,
            episode,
            episode_end,
            version,
        };
        assert_eq!(
            season_and_episode("S01E03"),
            Some(se("01", None, "03", None, None))
        );
        assert_eq!(
            season_and_episode("2x01"),
            Some(se("2", None, "01", None, None))
        );
        assert_eq!(
            season_and_episode("S01-02xE001-150"),
            Some(se("01", Some("02"), "001", Some("150"), None))
        );
        assert_eq!(
            season_and_episode("S01-02E001-EP150v2"),
            Some(se("01", Some("02"), "001", Some("150"), Some("2")))
        );
        assert_eq!(
            season_and_episode("1 EP3"),
            Some(se("1", None, "3", None, None))
        );
        assert_eq!(
            season_and_episode("3xE07"),
            Some(se("3", None, "07", None, None))
        );
        assert_eq!(
            season_and_episode("S2_E5"),
            Some(se("2", None, "5", None, None))
        );
    }

    #[test]
    fn season_and_episode_rejects_malformed() {
        for bad in [
            "",
            "S",
            "E03",
            "S01",
            "S01E",
            "S123E01",
            "S01E12345",
            "S01E03-",
            "S01E03v",
            "S01-E03",
            "SS01E03",
            "S01e03",
            "1X01",
        ] {
            assert_eq!(season_and_episode(bad), None, "{bad}");
        }
    }

    #[test]
    fn number_sign_episode_finds_first_valid_sign_anywhere() {
        assert_eq!(number_sign_episode("#05"), Some(("05", None, None)));
        assert_eq!(number_sign_episode("Show#12"), Some(("12", None, None)));
        assert_eq!(
            number_sign_episode("＃02-03v2"),
            Some(("02", Some("03"), Some("2")))
        );
        assert_eq!(number_sign_episode("#x #7~8"), Some(("7", Some("8"), None)));
        assert_eq!(number_sign_episode("#12345"), Some(("1234", None, None)));
        assert_eq!(number_sign_episode("#5-"), Some(("5", None, None)));
    }

    #[test]
    fn number_sign_episode_rejects_missing_sign_or_digits() {
        for bad in ["", "05", "#", "#x", "# 5", "＃"] {
            assert_eq!(number_sign_episode(bad), None, "{bad}");
        }
    }
}
