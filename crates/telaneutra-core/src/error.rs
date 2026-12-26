use std::fmt;

/// Why a value was rejected at a domain boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DomainError {
    /// A required string was empty or only whitespace.
    Empty {
        /// Field that was empty.
        field: &'static str,
    },
    /// A string exceeded its length budget.
    TooLong {
        /// Field that was too long.
        field: &'static str,
        /// Maximum accepted length in bytes.
        max: usize,
    },
    /// A string contained a character its type cannot carry.
    InvalidCharacter {
        /// Field containing the character.
        field: &'static str,
    },
    /// A URL was malformed or used a scheme its type does not allow.
    InvalidUrl {
        /// Field containing the URL.
        field: &'static str,
    },
    /// An info hash was not 40 or 64 hex characters.
    InvalidInfoHash,
    /// A language tag was not a plausible BCP 47 tag.
    InvalidLanguage,
    /// A calendar date did not exist or was not `YYYY-MM-DD`.
    InvalidDate,
    /// A number fell outside the range its type represents.
    OutOfRange {
        /// Field that was out of range.
        field: &'static str,
    },
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { field } => write!(f, "{field} must not be empty"),
            Self::TooLong { field, max } => write!(f, "{field} exceeds {max} bytes"),
            Self::InvalidCharacter { field } => {
                write!(f, "{field} contains an invalid character")
            }
            Self::InvalidUrl { field } => write!(f, "{field} is not a valid URL"),
            Self::InvalidInfoHash => write!(f, "info hash must be 40 or 64 hex characters"),
            Self::InvalidLanguage => write!(f, "invalid language tag"),
            Self::InvalidDate => write!(f, "invalid calendar date"),
            Self::OutOfRange { field } => write!(f, "{field} is out of range"),
        }
    }
}

impl std::error::Error for DomainError {}

pub(crate) fn check_text(
    field: &'static str,
    value: &str,
    max: usize,
) -> Result<String, DomainError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(DomainError::Empty { field });
    }
    if trimmed.len() > max {
        return Err(DomainError::TooLong { field, max });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(DomainError::InvalidCharacter { field });
    }
    Ok(trimmed.to_owned())
}
