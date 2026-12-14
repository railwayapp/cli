//! The slug of a name: what a project, service, bucket or volume is called where only `[a-z0-9-]` may appear (a
//! Compose project, a container, a hostname, a directory).

/// `name` lowercased, every run of anything but `a-z` and `0-9` made one `-`, and `-` trimmed from both ends; `service`
/// when nothing is left, so a slug is never empty. Lowercasing is Unicode's, so a letter whose lowercase is ASCII
/// (the Kelvin sign `K`) counts as that letter; every other non-ASCII character is a separator.
pub fn slugify(name: &str) -> String {
    slugify_or(name, "service")
}

/// [`slugify`] with `empty` in place of `service` when nothing is left.
pub fn slugify_or(name: &str, empty: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut dash = false;
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            dash = false;
        } else if !dash {
            slug.push('-');
            dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        empty.to_string()
    } else {
        slug.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slug_is_lowercase_letters_digits_and_single_dashes() {
        for (name, slug) in [
            ("My App.v2", "my-app-v2"),
            ("--Launch__Pad--", "launch-pad"),
            ("a.b", "a-b"),
            ("Ünï", "n"),
            ("caf\u{e9} 2", "caf-2"),
            ("\u{212a}elvin", "kelvin"),
            ("\u{130}stanbul", "i-stanbul"),
            ("ΣΑΣ", "service"),
        ] {
            assert_eq!(slugify(name), slug, "{name}");
        }
    }

    /// The inputs on which the engine's two slugs used to disagree: the planner's said `service`, the one that names
    /// a Compose project from a directory said "" (an invalid project name, and a `/dev/shm/railway-dev-` path).
    #[test]
    fn a_name_with_nothing_usable_is_service() {
        for name in ["", "-", "--", "___", "...", "日本語", "🚀", " \t"] {
            assert_eq!(slugify(name), "service", "{name:?}");
        }
    }
}
