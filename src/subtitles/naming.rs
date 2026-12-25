//! What a sidecar file says about its track in the words after the film's name.

#[derive(Debug, Default, PartialEq)]
pub struct Named {
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub impaired: bool,
}

/// Reads `es.forced` from `Film.es.forced.srt`. Words without a meaning form the title.
pub fn read(words: &str) -> Named {
    let mut named = Named::default();
    let mut title = Vec::new();
    for word in words.rsplit('.') {
        let lower = word.to_ascii_lowercase();
        let language = crate::playback::language_code(&lower);
        if lower.contains("default") {
            named.default = true;
        } else if lower.contains("foreign") || lower.contains("forced") {
            named.forced = true;
        } else if let Some(code) = language
            && (named.language.is_none() || named.language.as_deref() == Some("hin"))
        {
            // "hi" is Hindi until another language shows that it meant hearing impaired.
            named.impaired |= named.language.is_some();
            named.language = Some(code.to_owned());
        } else if matches!(lower.as_str(), "cc" | "hi" | "sdh") {
            named.impaired = true;
        } else {
            title.push(word);
        }
    }
    title.reverse();
    named.title = Some(title.join(".")).filter(|title| !title.is_empty());
    named
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(words: &str) -> (Option<String>, Option<String>, [bool; 3]) {
        let named = read(words);
        let flags = [named.default, named.forced, named.impaired];
        (named.language, named.title, flags)
    }

    #[test]
    fn words_become_languages_flags_and_titles() {
        let language = |code: &str| Some(code.to_owned());
        assert_eq!(summary("en"), (language("eng"), None, [false; 3]));
        assert_eq!(
            summary("English.forced"),
            (language("eng"), None, [false, true, false])
        );
        // Jellyfin knows this language only as "Spanish; Castilian".
        assert_eq!(
            summary("Spanish.forced"),
            (None, Some("Spanish".into()), [false, true, false])
        );
        assert_eq!(summary("hi"), (language("hin"), None, [false; 3]));
        assert_eq!(
            summary("en.hi"),
            (language("eng"), None, [false, false, true])
        );
        assert_eq!(
            summary("pt-BR.default"),
            (language("pt-br"), None, [true, false, false])
        );
        assert_eq!(
            summary("Director's Notes.v2.eng.sdh"),
            (
                language("eng"),
                Some("Director's Notes.v2".into()),
                [false, false, true]
            )
        );
    }
}
