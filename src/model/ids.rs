use std::fmt::{self, Write as _};
use std::num::NonZeroU64;
use std::path::{Component, Path};
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

/// Pure domain validation failure produced by Layer 0 constructors and parsers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid {kind} `{value}`: {reason}")]
pub struct ValidationError {
    /// Human-readable domain type name.
    pub kind: &'static str,
    /// Rejected raw input.
    pub value: String,
    /// Reason the value was rejected.
    pub reason: &'static str,
}

impl ValidationError {
    /// Constructs a [`ValidationError`] for `kind` and rejected `value`.
    #[must_use]
    pub fn new(kind: &'static str, value: impl Into<String>, reason: &'static str) -> Self {
        Self {
            kind,
            value: value.into(),
            reason,
        }
    }
}

const MAX_CONCEPTUAL_FIX_CHARS: usize = 400;
const SHA256_HEX_LEN: usize = 64;
const MAX_ARTIFACT_KEY_LEN: usize = 64;
const MIN_COMMIT_ID_LEN: usize = 7;
const MAX_COMMIT_ID_LEN: usize = 64;
const MAX_IDENTIFIER_LEN: usize = 128;
const NON_BLANK_REASON: &str = "must contain at least one non-whitespace character";
const BACKTICK_FENCE: &str = "```";
const TILDE_FENCE: &str = "~~~";

/// Non-empty vector enforcing `len() >= 1` at construction and deserialization.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct NonEmptyVec<T>(#[schemars(length(min = 1))] Vec<T>);

impl<T> NonEmptyVec<T> {
    /// Constructs a [`NonEmptyVec`] if `items` contains at least one element.
    ///
    /// # Errors
    /// Returns [`ValidationError`] when `items` is empty.
    pub fn try_new(items: Vec<T>) -> Result<Self, ValidationError> {
        if items.is_empty() {
            return Err(ValidationError::new(
                "NonEmptyVec",
                "[]",
                "must contain at least one element",
            ));
        }
        Ok(Self(items))
    }

    /// Constructs a [`NonEmptyVec`] containing a single element.
    #[must_use]
    pub fn singleton(item: T) -> Self {
        Self(vec![item])
    }

    /// Constructs a [`NonEmptyVec`] from a mandatory head element and trailing items.
    #[must_use]
    pub fn from_first(first: T, mut rest: Vec<T>) -> Self {
        let mut items = Vec::with_capacity(rest.len().saturating_add(1));
        items.push(first);
        items.append(&mut rest);
        Self(items)
    }

    /// Returns the first element (infallible because `len() >= 1`).
    #[must_use]
    #[expect(
        clippy::indexing_slicing,
        reason = "NonEmptyVec invariant guarantees at least one element"
    )]
    pub fn first(&self) -> &T {
        &self.0[0]
    }

    /// Returns the underlying slice.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    /// Returns the number of elements (always at least `1`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns an iterator over elements in order.
    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.0.iter()
    }

    /// Consumes the wrapper and returns the inner `Vec`.
    #[must_use]
    pub fn into_vec(self) -> Vec<T> {
        self.0
    }
}

impl<'item, T> IntoIterator for &'item NonEmptyVec<T> {
    type Item = &'item T;
    type IntoIter = std::slice::Iter<'item, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NonEmptyVec<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let items = Vec::<T>::deserialize(deserializer)?;
        Self::try_new(items).map_err(serde::de::Error::custom)
    }
}

/// String guaranteed to contain at least one non-whitespace Unicode scalar value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct NonEmptyText(#[schemars(length(min = 1), regex(pattern = r"\S"))] String);

impl NonEmptyText {
    /// Parses a non-blank string.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if empty or whitespace-only.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(ValidationError::new(
                "NonEmptyText",
                value,
                NON_BLANK_REASON,
            ));
        }
        Ok(Self(value))
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for NonEmptyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Concise conceptual fix (`<= 400` Unicode scalar values, no code fences or diff hunks).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct ConceptualFix(#[schemars(length(min = 1, max = 400))] String);

impl ConceptualFix {
    /// Parses and validates a conceptual fix description.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if blank, longer than 400 Unicode scalar values,
    /// or containing fenced code blocks (` ``` ` / `~~~`) or unified diff headers/hunks.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(ValidationError::new(
                "ConceptualFix",
                value,
                NON_BLANK_REASON,
            ));
        }
        if value.chars().count() > MAX_CONCEPTUAL_FIX_CHARS {
            return Err(ValidationError::new(
                "ConceptualFix",
                value,
                "must be at most 400 Unicode characters",
            ));
        }
        let has_diff_line = value.lines().any(|line| {
            line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("@@ -")
        });
        if value.contains(BACKTICK_FENCE) || value.contains(TILDE_FENCE) || has_diff_line {
            return Err(ValidationError::new(
                "ConceptualFix",
                value,
                "must not contain fenced code blocks or unified diff hunks",
            ));
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for ConceptualFix {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for ConceptualFix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Validated artifact slug matching `^[a-z0-9][a-z0-9_-]{0,63}$`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct ArtifactKey(#[schemars(regex(pattern = r"^[a-z0-9][a-z0-9_-]{0,63}$"))] String);

impl ArtifactKey {
    /// Parses and validates an artifact slug.
    ///
    /// # Errors
    /// Returns [`ValidationError`] when `raw` fails slug rules.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        let bytes = value.as_bytes();
        let valid_len = !bytes.is_empty() && bytes.len() <= MAX_ARTIFACT_KEY_LEN;
        let valid_first = bytes
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
        let valid_rest = bytes.iter().skip(1).all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        });
        if valid_len && valid_first && valid_rest {
            Ok(Self(value))
        } else {
            Err(ValidationError::new(
                "ArtifactKey",
                value,
                "must match ^[a-z0-9][a-z0-9_-]{0,63}$",
            ))
        }
    }

    /// Returns the validated slug string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ArtifactKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for ArtifactKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Validated 64-character lowercase hexadecimal SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct Sha256Hex(#[schemars(regex(pattern = r"^[0-9a-f]{64}$"))] String);

impl Sha256Hex {
    /// Parses and validates a lowercase SHA-256 hex string.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if length is not 64 or any byte is not lowercase hex.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        let is_valid = value.len() == SHA256_HEX_LEN && is_lowercase_hex(&value);
        if is_valid {
            Ok(Self(value))
        } else {
            Err(ValidationError::new(
                "Sha256Hex",
                value,
                "must be 64 lowercase hexadecimal characters",
            ))
        }
    }

    /// Encodes a 32-byte raw SHA-256 digest into lowercase hex without failure.
    #[must_use]
    pub fn from_digest(bytes: [u8; 32]) -> Self {
        let mut encoded = String::with_capacity(SHA256_HEX_LEN);
        for byte in bytes {
            let _ = write!(encoded, "{byte:02x}");
        }
        Self(encoded)
    }

    /// Returns the underlying lowercase hex digest.
    #[cfg(test)]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Sha256Hex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Immutable VCS commit or tree identifier (7–64 lowercase ASCII hex characters).
///
/// Rejects mutable `jj` change IDs, uppercase variants, ambiguous short prefixes,
/// leading dashes, and unbounded strings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct CommitId(#[schemars(regex(pattern = r"^[0-9a-f]{7,64}$"))] String);

impl CommitId {
    /// Parses and validates a lowercase hexadecimal VCS commit or tree ID.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if length is outside `7..=64` or any byte is not lowercase hex.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if !(MIN_COMMIT_ID_LEN..=MAX_COMMIT_ID_LEN).contains(&value.len())
            || !is_lowercase_hex(&value)
        {
            return Err(ValidationError::new(
                "CommitId",
                value,
                "must be 7 to 64 lowercase ASCII hexadecimal characters",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the underlying immutable identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for CommitId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Normalized workspace-relative path forbidding roots, drive prefixes, control chars, and `..`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct WorkspaceRelPath(#[schemars(length(min = 1))] String);

impl WorkspaceRelPath {
    /// Parses and normalizes a workspace-relative POSIX path.
    ///
    /// # Errors
    /// Returns [`ValidationError`] on empty input, control characters, backslashes,
    /// absolute/drive-prefixed paths, or `..` segments.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty()
            || value.contains('\\')
            || value.chars().any(char::is_control)
            || value.starts_with('/')
        {
            return Err(ValidationError::new(
                "WorkspaceRelPath",
                value,
                "must be a non-empty relative path without backslashes or control characters",
            ));
        }
        let mut segments = Vec::new();
        for component in Path::new(&value).components() {
            match component {
                Component::Normal(segment) => {
                    let text = segment.to_string_lossy();
                    if segments.is_empty() && has_windows_drive_prefix(&text) {
                        return Err(ValidationError::new(
                            "WorkspaceRelPath",
                            value,
                            "must not contain a drive prefix",
                        ));
                    }
                    segments.push(text.into_owned());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ValidationError::new(
                        "WorkspaceRelPath",
                        value,
                        "must not contain root, prefix, or `..` segments",
                    ));
                }
            }
        }
        if segments.is_empty() {
            return Err(ValidationError::new(
                "WorkspaceRelPath",
                value,
                "must refer to a path beneath the workspace root",
            ));
        }
        Ok(Self(segments.join("/")))
    }

    /// Returns the normalized `/`-separated relative path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for WorkspaceRelPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for WorkspaceRelPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Whole-second duration (including `0`) preventing silent sub-second wire truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seconds(u64);

impl Seconds {
    /// Constructs a [`Seconds`] value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
}

/// Strictly positive whole-second duration preventing zero deadlines and sub-second truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NonZeroSeconds(NonZeroU64);

impl NonZeroSeconds {
    /// Constructs a [`NonZeroSeconds`] value from a non-zero count.
    #[must_use]
    pub const fn new(value: NonZeroU64) -> Self {
        Self(value)
    }

    /// Converts to [`std::time::Duration`].
    #[must_use]
    pub const fn as_duration(self) -> Duration {
        Duration::from_secs(self.0.get())
    }
}

macro_rules! bounded_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(
            #[schemars(regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9_:-]{0,127}$"))] String,
        );

        impl $name {
            /// Parses and validates an identifier matching `^[A-Za-z0-9][A-Za-z0-9_:-]{0,127}$`.
            ///
            /// # Errors
            /// Returns [`ValidationError`] if the identifier violates length or character rules.
            pub fn try_new(raw: impl Into<String>) -> Result<Self, ValidationError> {
                let value = raw.into();
                if !is_valid_bounded_id(&value) {
                    return Err(ValidationError::new(
                        stringify!($name),
                        value,
                        "must match ^[A-Za-z0-9][A-Za-z0-9_:-]{0,127}$",
                    ));
                }
                Ok(Self(value))
            }

            /// Returns the underlying identifier string.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::try_new(raw).map_err(serde::de::Error::custom)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

bounded_id!(
    TurnId,
    "Unique identifier tying an emitted effect to its applied result."
);
bounded_id!(
    ArtifactVersionId,
    "Identifier for an immutable versioned artifact record."
);
bounded_id!(StateId, "Identifier for a stage node inside a state graph.");
bounded_id!(
    FrameId,
    "Identifier for an active or historical call-stack frame."
);
bounded_id!(GraphId, "Identifier for a declarative state-graph preset.");
bounded_id!(
    EscalationId,
    "Unique identifier tying a `PausedForHuman` effect to its `resume` decision."
);

fn is_lowercase_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_valid_bounded_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IDENTIFIER_LEN {
        return false;
    }
    let valid_first = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let valid_rest = bytes
        .iter()
        .skip(1)
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b':' | b'-'));
    valid_first && valid_rest
}

const fn has_windows_drive_prefix(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;

    #[test]
    fn sha256_hex_enforces_64_lowercase_hex_chars_and_from_digest() {
        let valid = Sha256Hex::try_new("0".repeat(64));
        let uppercase = Sha256Hex::try_new("A".repeat(64));
        let short = Sha256Hex::try_new("deadbeef");
        let digest = Sha256Hex::from_digest([0xab; 32]);
        assert!(valid.is_ok());
        assert!(uppercase.is_err());
        assert!(short.is_err());
        assert_eq!(digest.as_str(), "ab".repeat(32));
    }

    #[rstest]
    #[case("--evil", false)]
    #[case("zqmmuzxq", false)]
    #[case("0", false)]
    #[case("DEADBEEF01", false)]
    #[case("deadbeef01", true)]
    fn commit_id_validation(#[case] raw: &str, #[case] expected_ok: bool) {
        assert_eq!(CommitId::try_new(raw).is_ok(), expected_ok);
    }

    #[rstest]
    #[case("research-v1_final", true)]
    #[case("../escape", false)]
    #[case("Upper", false)]
    #[case("", false)]
    fn artifact_key_enforces_slug_pattern(#[case] raw: &str, #[case] expected_ok: bool) {
        assert_eq!(ArtifactKey::try_new(raw).is_ok(), expected_ok);
    }

    #[rstest]
    #[case("turn-001", true)]
    #[case("  ", false)]
    #[case("has space", false)]
    #[case("../evil", false)]
    #[case("-flag", false)]
    fn bounded_id_rejects_unsafe_inputs(#[case] raw: &str, #[case] expected_ok: bool) {
        assert_eq!(TurnId::try_new(raw).is_ok(), expected_ok);
    }

    #[rstest]
    #[case("./src/lib.rs", Some("src/lib.rs"))]
    #[case("../escape.rs", None)]
    #[case("/abs/path.rs", None)]
    #[case("C:foo.rs", None)]
    #[case("a\\b.rs", None)]
    #[case(".", None)]
    #[case("bad\0path", None)]
    fn workspace_rel_path_normalization(#[case] raw: &str, #[case] expected: Option<&str>) {
        let parsed = WorkspaceRelPath::try_new(raw).ok();
        assert_eq!(parsed.as_ref().map(WorkspaceRelPath::as_str), expected);
    }

    #[test]
    fn non_empty_vec_rejects_empty_and_supports_singleton() {
        let empty: Result<NonEmptyVec<String>, _> = serde_json::from_str("[]");
        let single = NonEmptyVec::singleton(7u32);
        let pair = NonEmptyVec::from_first(1u32, vec![2, 3]);
        assert!(empty.is_err());
        assert_eq!(*single.first(), 7);
        assert_eq!(pair.as_slice(), &[1, 2, 3]);
    }
}
