//! Rules over a path an agent or a request names inside a workspace: whether it stays inside, and whether it is a
//! place secrets are kept.

/// `path` as a workspace-relative, `/`-separated path that stays inside the workspace, or `None`: for an empty path,
/// a NUL, a `..`, an absolute or drive-letter path, a path that is only `.` and separators, and anything under the
/// top-level `.git`. Backslashes separate as slashes do; `.` and empty parts are dropped.
pub fn inside_path(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        parts.push(part);
    }
    let drive =
        |part: &str| matches!(part.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    let first = *parts.first()?;
    if drive(first) || first == ".git" || path.starts_with('/') || path.starts_with('\\') {
        return None;
    }
    Some(parts.join("/"))
}

/// Whether the file at `path` is, by its name, a place secrets are kept: a `.env` file (`.env`, `.env.<anything>`,
/// `<anything>.env`) or `.envrc`, unless its name ends in a template's suffix (`.example`, `.sample`, `.template`,
/// `.dist`, `.defaults`); a key or keystore (`.pem`, `.key`, `.p12`, `.pfx`, `.jks`, `.keystore`); an SSH private key,
/// `.netrc`, `.pgpass`, `credentials.json`, `service-account*.json`, `.htpasswd`; or `.aws/credentials`. Names are
/// compared lowercased. One rule for both places that ask: what an agent may read of the workspace, and what a seed or
/// snapshot leaves out.
pub fn secret_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("").to_lowercase();
    let env_like = name == ".env"
        || (name.starts_with(".env.") && name.len() > ".env.".len())
        || name.ends_with(".env")
        || name == ".envrc";
    if env_like {
        const TEMPLATES: [&str; 5] = [".example", ".sample", ".template", ".dist", ".defaults"];
        return !TEMPLATES.iter().any(|t| name.ends_with(t));
    }
    const KEYS: [&str; 6] = [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore"];
    if KEYS.iter().any(|ext| name.ends_with(ext)) {
        return true;
    }
    const NAMED: [&str; 8] = [
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        ".netrc",
        ".pgpass",
        "credentials.json",
        ".htpasswd",
    ];
    if NAMED.contains(&name.as_str())
        || (name.starts_with("service-account") && name.ends_with(".json"))
    {
        return true;
    }
    path == ".aws/credentials" || path.ends_with("/.aws/credentials")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names on which the engine's two rules used to disagree: the one that guarded what an agent may read
    /// (a regular expression whose `.` stops at a line break) said "not secret", the one that kept files out of a
    /// snapshot said "secret". Both now say secret.
    #[test]
    fn a_name_with_a_line_break_is_judged_as_any_other() {
        for path in [
            ".env.\n",
            ".env.a\nb",
            "dir/.env.\nlocal",
            "service-account\n.json",
            "service-account-\nci.json",
        ] {
            assert!(secret_file(path), "{path:?}");
        }
        assert!(
            !secret_file(".env.a\n.example"),
            "a template stays readable"
        );
    }
}
