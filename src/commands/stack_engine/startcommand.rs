//! How production runs a start command (and each pre-deploy command): a port of Railway's production start-command parser (`startcommand.go`: `Parse`, `Argv`) and of the go-shellwords v1.0.12 parser it calls
//! (`shellwords.Parse`, ParseEnv and ParseBacktick off), with its tests.
//!
//! For an image of type DOCKER or UNSPECIFIED (a Dockerfile build, a plain image) the words ARE the entrypoint and no
//! shell runs: variables stay literal, `a && b` runs only `a`. NIXPACKS and RAILPACK keep the image's own entrypoint
//! and hand it the whole string. BUILDPACK runs `launcher` with the words. A string that does not split is an error
//! for every type, and Railway fails the deploy.

/// stacker `ImageType`, as Railway's build-driver mapping gives it from the build driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageType {
    Unspecified,
    Docker,
    /// Never given by Railway's build-driver mapping today; kept as `Argv` has it.
    #[cfg_attr(not(test), allow(dead_code))]
    Buildpack,
    Nixpacks,
    Railpack,
}

impl ImageType {
    /// The type production gives the image a service runs: its builder (`railpack` or `dockerfile`, as the plan
    /// says it) when the plan builds it, or when it runs the image that builder made for it (its fallback build);
    /// a plain image otherwise (`UNSPECIFIED`).
    pub fn of(build: Option<&str>, fallback: Option<&str>) -> ImageType {
        match build.or(fallback) {
            Some("railpack") => ImageType::Railpack,
            Some("nixpacks") => ImageType::Nixpacks,
            Some(_) => ImageType::Docker,
            None => ImageType::Unspecified,
        }
    }

    /// Whether the command runs as words, with no shell between it and the program.
    pub fn runs_words(self) -> bool {
        matches!(self, ImageType::Docker | ImageType::Unspecified)
    }
}

/// What `shellwords.Parse` read of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Words {
    pub words: Vec<String>,
    /// The text from where the parser stopped at `;`, `&`, `|`, `<` or `>` (outside quotes): dropped. A word just
    /// before a `>` that starts with a digit (`2>&1`) is dropped with it.
    pub dropped: Option<String>,
    /// Per word of `words`: whether that word holds a `$` or a backtick outside single quotes (a shell would have
    /// expanded it; here it is passed as written).
    pub shell_in: Vec<bool>,
}

/// go-shellwords v1.0.12 `Parser.Parse` with ParseEnv and ParseBacktick off. `Err` where it fails ("invalid
/// command line string").
pub fn shell_words(line: &str) -> Result<Words, ()> {
    let mut args: Vec<String> = Vec::new();
    let mut buf = String::new();
    let (mut escaped, mut double_quoted, mut single_quoted, mut back_quote, mut dollar_quote) =
        (false, false, false, false, false);
    #[derive(PartialEq, Clone, Copy)]
    enum Got {
        No,
        Single,
        Quoted,
    }
    let mut got = Got::No;
    let mut stopped: Option<usize> = None;
    let mut shell_in: Vec<bool> = Vec::new();
    let mut word_shell = false;

    for (at, r) in line.char_indices() {
        if escaped {
            buf.push(r);
            escaped = false;
            got = Got::Single;
            continue;
        }
        if r == '\\' {
            if single_quoted {
                buf.push(r);
            } else {
                escaped = true;
            }
            continue;
        }
        if matches!(r, ' ' | '\t' | '\r' | '\n') {
            if single_quoted || double_quoted || back_quote || dollar_quote {
                buf.push(r);
            } else if got != Got::No {
                args.push(std::mem::take(&mut buf));
                shell_in.push(std::mem::take(&mut word_shell));
                got = Got::No;
            }
            continue;
        }
        match r {
            '`' => {
                if !single_quoted && !double_quoted && !dollar_quote {
                    back_quote = !back_quote;
                }
                if !single_quoted {
                    word_shell = true;
                }
            }
            ')' => {
                if !single_quoted && !double_quoted && !back_quote {
                    dollar_quote = !dollar_quote;
                }
            }
            '(' => {
                if !single_quoted && !double_quoted && !back_quote {
                    if !dollar_quote && buf.ends_with('$') {
                        dollar_quote = true;
                        buf.push('(');
                        continue;
                    }
                    return Err(());
                }
            }
            '"' => {
                if !single_quoted && !dollar_quote {
                    if double_quoted {
                        got = Got::Quoted;
                    }
                    double_quoted = !double_quoted;
                    continue;
                }
            }
            '\'' => {
                if !double_quoted && !dollar_quote {
                    if single_quoted {
                        got = Got::Quoted;
                    }
                    single_quoted = !single_quoted;
                    continue;
                }
            }
            ';' | '&' | '|' | '<' | '>' => {
                if !(single_quoted || double_quoted || back_quote || dollar_quote) {
                    let mut from = at;
                    if r == '>' && buf.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                        got = Got::No;
                        from = at - buf.len();
                    }
                    stopped = Some(from);
                    break;
                }
            }
            '$' if !single_quoted => {
                word_shell = true;
            }
            _ => {}
        }
        got = Got::Single;
        buf.push(r);
    }
    if got != Got::No {
        args.push(buf);
        shell_in.push(word_shell);
    }
    if escaped || single_quoted || double_quoted || back_quote || dollar_quote {
        return Err(());
    }
    Ok(Words {
        words: args,
        dropped: stopped.map(|at| line[at..].trim().to_string()),
        shell_in,
    })
}

/// startcommand.go `Parse`, with its error text (the server matches it).
pub fn parse(start_command: &str) -> Result<Words, String> {
    shell_words(start_command)
        .map_err(|()| format!("failed to parse start command `{start_command}`"))
}

/// The entrypoint and cmd (stacker `spec.Entrypoint`, `spec.Command`).
pub type Argv = (Option<Vec<String>>, Option<Vec<String>>);

/// startcommand.go `Argv`: the entrypoint and cmd that run a non-empty start command in an image of type
/// `image_type` whose own entrypoint is `image_entrypoint` (`None` where the image's own is kept unread).
pub fn argv(
    start_command: &str,
    image_type: ImageType,
    image_entrypoint: Option<&[String]>,
) -> Result<Argv, String> {
    let words = parse(start_command)?.words;
    Ok(match image_type {
        ImageType::Buildpack => (Some(vec!["launcher".into()]), Some(words)),
        ImageType::Nixpacks | ImageType::Railpack => (
            image_entrypoint.map(<[String]>::to_vec),
            Some(vec![start_command.to_string()]),
        ),
        ImageType::Docker | ImageType::Unspecified => (Some(words), None),
    })
}

/// What a plan says of one command production runs as words: a sentence where production runs less of it than
/// it says, or passes shell syntax in it as written (Ok), or the sentence that blocks the service (Err).
/// `what` is "start command" or "pre-deploy command".
pub fn said_of(what: &str, command: &str, image_type: ImageType) -> Result<Option<String>, String> {
    let words = match shell_words(command) {
        Ok(words) => words,
        Err(()) => {
            return Err(format!(
                "the {what} `{command}` does not split into words (an unclosed quote, a trailing backslash or a bare bracket): Railway fails this service's deploy. Fix the {what}, or remove it."
            ));
        }
    };
    if !image_type.runs_words() {
        return Ok(None);
    }
    let runs = words.words.join(" ");
    // A command that names a shell (`sh -c "..."`) hands its script word to that shell, which expands it.
    let script = shell_script(&words.words);
    let shell = if script.is_some() {
        "Railway runs it without a shell around it; put it inside the quoted script to run it."
    } else {
        "Railway runs it without a shell; wrap it in sh -c '...' to use one."
    };
    let literal_outside = words
        .shell_in
        .iter()
        .enumerate()
        .any(|(at, shell)| *shell && Some(at) != script);
    Ok(match &words.dropped {
        Some(dropped) => Some(format!(
            "Railway runs only `{runs}` of this {what}: `{dropped}` is dropped. {shell}"
        )),
        None if literal_outside => Some(format!(
            "Railway passes $ and backticks in this {what} as written, not expanded: `{runs}`. {shell}"
        )),
        None => None,
    })
}

/// The index of the script word of a command that runs a shell with `-c`: the first word's basename is sh, bash,
/// dash, ash, zsh or ksh, and an option before the script is `-c` or a flag group ending in `c` (`-lc`, `-ec`).
fn shell_script(words: &[String]) -> Option<usize> {
    let program = words.first()?;
    let name = program.rsplit('/').next().unwrap_or(program);
    if !matches!(name, "sh" | "bash" | "dash" | "ash" | "zsh" | "ksh") {
        return None;
    }
    let mut c = false;
    for (at, word) in words.iter().enumerate().skip(1) {
        match word.strip_prefix('-') {
            Some(flags) if !flags.is_empty() && !flags.starts_with('-') => {
                if flags.chars().all(|f| f.is_ascii_alphabetic()) && flags.ends_with('c') {
                    c = true;
                }
            }
            _ => return c.then_some(at),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// startcommand_test.go `TestArgv`, case for case.
    #[test]
    fn argv_runs_a_start_command_as_production_does() {
        let img_entry = strings(&["/bin/bash", "-c"]);
        let quoted = r#"node server.js --port "80 81""#;
        let quoted_words = strings(&["node", "server.js", "--port", "80 81"]);
        // (image, start command, image type, the image's entrypoint, the entrypoint and the command wanted)
        type Case<'a> = (
            &'a str,
            &'a str,
            ImageType,
            Option<&'a [String]>,
            Option<Vec<String>>,
            Option<Vec<String>>,
        );
        let cases: Vec<Case> = vec![
            (
                "docker",
                quoted,
                ImageType::Docker,
                Some(&img_entry),
                Some(quoted_words.clone()),
                None,
            ),
            (
                "unspecified",
                quoted,
                ImageType::Unspecified,
                Some(&img_entry),
                Some(quoted_words.clone()),
                None,
            ),
            (
                "buildpack",
                quoted,
                ImageType::Buildpack,
                Some(&img_entry),
                Some(strings(&["launcher"])),
                Some(quoted_words.clone()),
            ),
            (
                "nixpacks",
                quoted,
                ImageType::Nixpacks,
                Some(&img_entry),
                Some(img_entry.clone()),
                Some(strings(&[quoted])),
            ),
            (
                "railpack",
                quoted,
                ImageType::Railpack,
                Some(&img_entry),
                Some(img_entry.clone()),
                Some(strings(&[quoted])),
            ),
            (
                "railpack with no image entrypoint",
                quoted,
                ImageType::Railpack,
                None,
                None,
                Some(strings(&[quoted])),
            ),
            (
                "variables stay literal",
                "echo $PORT ${HOME}",
                ImageType::Docker,
                None,
                Some(strings(&["echo", "$PORT", "${HOME}"])),
                None,
            ),
            (
                "docker stops at &&",
                "npm run migrate && npm start",
                ImageType::Docker,
                None,
                Some(strings(&["npm", "run", "migrate"])),
                None,
            ),
            (
                "railpack keeps &&",
                "npm run migrate && npm start",
                ImageType::Railpack,
                Some(&img_entry),
                Some(img_entry.clone()),
                Some(strings(&["npm run migrate && npm start"])),
            ),
            (
                "whitespace only",
                "   ",
                ImageType::Docker,
                Some(&img_entry),
                Some(vec![]),
                None,
            ),
        ];
        for (name, start, image_type, entry, want_entrypoint, want_cmd) in cases {
            let (entrypoint, cmd) =
                argv(start, image_type, entry).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(entrypoint, want_entrypoint, "{name}");
            assert_eq!(cmd, want_cmd, "{name}");
        }
        for image_type in [ImageType::Docker, ImageType::Buildpack, ImageType::Railpack] {
            assert_eq!(
                argv(r#"echo "unterminated"#, image_type, Some(&img_entry)),
                Err("failed to parse start command `echo \"unterminated`".to_string())
            );
        }
    }
}
