//! Options are separate words following a shared link. URL validation, including
//! which platforms may use these options, belongs to the link and job handlers.

#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
pub struct Flags {
    pub dub: bool,
    pub subs: bool,
}

const SUBS_HELP: &str = "Для русских субтитров добавьте после ссылки «-s russ». Для русской озвучки используйте «-rus».";
const FLAGS_HELP: &str =
    "После ссылки укажите «-rus» для озвучки, «-s russ» для субтитров или оба параметра вместе.";

impl Flags {
    pub fn label(self) -> &'static str {
        match (self.dub, self.subs) {
            (false, false) => "Видео",
            (true, false) => "Русская озвучка",
            (false, true) => "Русские субтитры",
            (true, true) => "Русская озвучка и субтитры",
        }
    }

    /// The persisted inline choice and its deep link must describe the same job.
    pub fn query(self, url: &str) -> String {
        let audio = if self.dub { " -rus" } else { "" };
        let captions = if self.subs { " -s russ" } else { "" };
        format!("{url}{audio}{captions}")
    }

    /// Keep old unmodified file IDs usable and isolate all translated variants.
    pub fn key(self, url: &str) -> String {
        let variant = match (self.dub, self.subs) {
            (false, false) => return url.to_owned(),
            (true, false) => "rus",
            (false, true) => "subs-ru",
            (true, true) => "rus+subs-ru",
        };
        format!("flags:v1:{variant}:{url}")
    }
}

// This only locates a word boundary. It must never authorize a download.
fn looks_like_link(word: &str) -> bool {
    let word = word.trim_start_matches(['(', '[', '{', '<', '«', '„', '“', '"', '\'', '`', '🔗']);
    let address = match word.split_once("://") {
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") =>
        {
            rest
        }
        Some(_) => return false,
        None => word,
    };
    let Some((host, path)) = address.split_once('/') else {
        return false;
    };
    !path.is_empty()
        && host.contains('.')
        && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
}

pub fn parse(text: &str) -> Result<(&str, Flags), &'static str> {
    let plain = (text, Flags::default());
    // Scan backwards so a flag-like word in the description or an earlier link
    // can never override the options of the final URL.
    let mut prefix = text.trim_end();
    let mut words = prefix.split_whitespace().rev();
    let Some(link) = words.find(|word| {
        if looks_like_link(word) {
            return true;
        }
        prefix = prefix[..prefix.len() - word.len()].trim_end();
        false
    }) else {
        return Ok(plain);
    };
    debug_assert!(prefix.ends_with(link));
    let mut options = text[prefix.len()..].split_whitespace();
    let mut flags = Flags::default();
    while let Some(option) = options.next() {
        if option.eq_ignore_ascii_case("-rus") {
            flags.dub = true;
        } else if option.eq_ignore_ascii_case("-s") {
            if !options
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("russ"))
            {
                return Err(SUBS_HELP);
            }
            flags.subs = true;
        } else if flags == Flags::default() {
            return Ok(plain);
        } else {
            return Err(FLAGS_HELP);
        }
    }
    if flags == Flags::default() {
        return Ok(plain);
    }
    Ok((prefix, flags))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUB: Flags = Flags {
        dub: true,
        subs: false,
    };
    const SUBS: Flags = Flags {
        dub: false,
        subs: true,
    };
    const BOTH: Flags = Flags {
        dub: true,
        subs: true,
    };

    #[test]
    fn variants_are_separate_and_case_insensitive() {
        let original = "  Смотри эту запись 🔗(https://youtu.be/abc?si=2#t=18).";
        for (tail, expected) in [
            (" -rus", DUB),
            ("\t-RuS   ", DUB),
            ("\n-s\tRUSS", SUBS),
            ("  -S  russ -RUS ", BOTH),
            ("\u{a0}-rus\n-s Russ", BOTH),
            (" -rus -rus", DUB),
        ] {
            let input = format!("{original}{tail}");
            assert_eq!(parse(&input), Ok((original, expected)));
        }
        assert_eq!(parse("youtu.be/x -s russ"), Ok(("youtu.be/x", SUBS)));
        assert_eq!(
            parse("HTTPS://M.YOUTUBE.COM:443/watch?v=-rus -rus"),
            Ok(("HTTPS://M.YOUTUBE.COM:443/watch?v=-rus", DUB))
        );
    }

    #[test]
    fn no_flags_does_not_change_the_text() {
        for input in [
            "",
            "  ",
            "-rus",
            "-s en",
            "-русский текст",
            "почта@example.com -rus",
            "описание -s russ",
            "Ссылка -rus https://youtu.be/example",
            "  youtube.com/watch?v=abc-rus&next=-s  ",
            "https://youtu.be/abc?test=-s%20russ#-rus",
            "https://youtu.be/abc - обычный комментарий",
            "https://youtu.be/abc -sunny",
            "https://youtu.be/abc -русская озвучка",
            "https://youtu.be/abc -rus https://youtu.be/second",
        ] {
            assert_eq!(parse(input), Ok((input, Flags::default())), "{input}");
        }
    }

    #[test]
    fn invalid_subtitle_language_is_explained() {
        for tail in ["-s", "-S EN", "-rus -s", "-s rus", "-s -rus", "-s en -rus"] {
            let input = format!("https://www.youtube.com/watch?v=abc {tail}");
            assert!(parse(&input).unwrap_err().contains("-s russ"));
        }
    }

    #[test]
    fn persisted_queries_round_trip() {
        let url = "https://youtu.be/abc?si=1";
        for flags in [Flags::default(), DUB, SUBS, BOTH] {
            let query = flags.query(url);
            assert_eq!(parse(&query), Ok((url, flags)));
        }
    }

    #[test]
    fn variants_cannot_hit_the_original_file_cache() {
        let url = "https://youtu.be/abc?si=1";
        let keys = [Flags::default(), DUB, SUBS, BOTH].map(|flags| flags.key(url));
        assert_eq!(keys[0], url);
        for (index, key) in keys.iter().enumerate() {
            assert!(key.ends_with(url));
            assert!(!keys[..index].contains(key));
        }
    }
}
