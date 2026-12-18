//! [`Redactor`]: takes a stack's secret values out of text hoster records, as architecture
//! §5.5 does for exec output and ADR-0076 §7 for a terminal's command line.

use std::borrow::Cow;

use super::SecretValue;

/// Replaces secret values in text with [`Self::REDACTED`]. Values shorter than
/// [`Self::MIN_CHARS`] are not redacted: they would match everywhere (architecture §5.5).
/// A secret containing another is redacted whole, since the longest values go first.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Redactor {
    /// The values to redact, longest first.
    secrets: Vec<SecretValue>,
}

impl Redactor {
    /// What [`Self::redact`] puts in place of a secret value.
    pub const REDACTED: &str = "<redacted>";
    /// Shorter secret values are not redacted.
    pub const MIN_CHARS: usize = 4;

    /// Also redacts `secrets` (those of [`Self::MIN_CHARS`] or more).
    pub fn redacting<'a>(mut self, secrets: impl IntoIterator<Item = &'a SecretValue>) -> Self {
        self.secrets.extend(
            secrets
                .into_iter()
                .filter(|s| s.expose().chars().count() >= Self::MIN_CHARS)
                .cloned(),
        );
        self.sorted()
    }

    /// Also redacts the secrets of config files (ADR-0057 §6): each whole value like
    /// [`Self::redacting`], and each of its lines, trimmed, on its own. Text that shows one
    /// line of a credentials file must not show it either.
    pub fn redacting_lines<'a>(self, files: impl IntoIterator<Item = &'a SecretValue>) -> Self {
        let files: Vec<&SecretValue> = files.into_iter().collect();
        let lines: Vec<SecretValue> = files
            .iter()
            .flat_map(|file| file.expose().lines())
            .map(|line| SecretValue::from(line.trim()))
            .collect();
        self.redacting(files).redacting(&lines)
    }

    /// `text` with every secret value replaced by [`Self::REDACTED`].
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for secret in &self.secrets {
            if text.contains(secret.expose()) {
                text = Cow::Owned(text.replace(secret.expose(), Self::REDACTED));
            }
        }
        text
    }

    /// Longest first, so a secret containing another is redacted whole.
    fn sorted(mut self) -> Self {
        self.secrets.sort_by(|a, b| {
            let (a, b) = (a.expose(), b.expose());
            b.len().cmp(&a.len()).then_with(|| a.cmp(b))
        });
        self.secrets.dedup();
        self
    }
}

/// How many values it holds, never the values.
impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}
