//! An operator's command line for a terminal, split into argv like POSIX shell words (ADR-0076
//! §1): quotes and backslashes, no expansion, run without a shell.

use std::str::FromStr;

/// argv from a command line. `psql -U 'app user' "db \"x\""` is `["psql", "-U", "app user",
/// "db \"x\""]`. Single quotes keep everything up to the next one; inside double quotes a
/// backslash escapes only `$`, `` ` ``, `"`, `\` and a newline; elsewhere it escapes any
/// character. Nothing is expanded: `$HOME`, `*` and `~` stay as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CommandLine(Vec<String>);

/// The words; empty for a blank line.
impl From<CommandLine> for Vec<String> {
    fn from(line: CommandLine) -> Self {
        line.0
    }
}

/// Why a command line cannot be split.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum CommandLineError {
    #[error("a single quote is not closed")]
    OpenSingleQuote,
    #[error("a double quote is not closed")]
    OpenDoubleQuote,
    #[error("it ends with a backslash")]
    TrailingBackslash,
}

impl FromStr for CommandLine {
    type Err = CommandLineError;

    fn from_str(line: &str) -> Result<Self, Self::Err> {
        let mut words = Vec::new();
        // The word being read; `None` between words, so `''` still makes an empty word.
        let mut word: Option<String> = None;
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                c if c.is_whitespace() => {
                    if let Some(done) = word.take() {
                        words.push(done);
                    }
                }
                '\'' => {
                    let word = word.get_or_insert_with(String::new);
                    loop {
                        match chars.next() {
                            Some('\'') => break,
                            Some(c) => word.push(c),
                            None => return Err(CommandLineError::OpenSingleQuote),
                        }
                    }
                }
                '"' => {
                    let word = word.get_or_insert_with(String::new);
                    loop {
                        match chars.next() {
                            Some('"') => break,
                            Some('\\') => match chars.next() {
                                Some('\n') => {}
                                Some(c @ ('$' | '`' | '"' | '\\')) => word.push(c),
                                Some(c) => {
                                    word.push('\\');
                                    word.push(c);
                                }
                                None => return Err(CommandLineError::OpenDoubleQuote),
                            },
                            Some(c) => word.push(c),
                            None => return Err(CommandLineError::OpenDoubleQuote),
                        }
                    }
                }
                '\\' => match chars.next() {
                    // A line continuation joins the words around it.
                    Some('\n') => {}
                    Some(c) => word.get_or_insert_with(String::new).push(c),
                    None => return Err(CommandLineError::TrailingBackslash),
                },
                c => word.get_or_insert_with(String::new).push(c),
            }
        }
        words.extend(word);
        Ok(Self(words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<String> {
        line.parse::<CommandLine>().unwrap().into()
    }

    #[test]
    fn words_split_at_whitespace() {
        assert_eq!(argv("psql -U postgres"), ["psql", "-U", "postgres"]);
        assert_eq!(argv("  ls\t-la  \n /data "), ["ls", "-la", "/data"]);
        assert!(argv("").is_empty());
        assert!(argv("   ").is_empty());
    }

    #[test]
    fn quotes_group_and_nothing_expands() {
        assert_eq!(argv("echo 'a b' \"c d\""), ["echo", "a b", "c d"]);
        assert_eq!(
            argv("echo $HOME * ~ `id`"),
            ["echo", "$HOME", "*", "~", "`id`"]
        );
        assert_eq!(argv("echo '$HOME'"), ["echo", "$HOME"]);
        assert_eq!(argv("a''b x'y'\"z\""), ["ab", "xyz"]);
        assert_eq!(argv("echo '' \"\""), ["echo", "", ""]);
        assert_eq!(argv("echo 'it\\'"), ["echo", "it\\"]);
    }

    #[test]
    fn backslashes_escape_as_in_sh() {
        assert_eq!(argv(r"echo a\ b \'x\'"), ["echo", "a b", "'x'"]);
        assert_eq!(
            argv(r#"echo "a \"q\" \$x \\ \n""#),
            ["echo", r#"a "q" $x \ \n"#]
        );
        assert_eq!(argv("echo a\\\nb"), ["echo", "ab"]);
    }

    #[test]
    fn unfinished_lines_are_refused() {
        let error = |line: &str| line.parse::<CommandLine>().unwrap_err();
        assert_eq!(error("echo 'a"), CommandLineError::OpenSingleQuote);
        assert_eq!(error("echo \"a"), CommandLineError::OpenDoubleQuote);
        assert_eq!(error("echo \"a\\"), CommandLineError::OpenDoubleQuote);
        assert_eq!(error("echo a\\"), CommandLineError::TrailingBackslash);
    }
}
