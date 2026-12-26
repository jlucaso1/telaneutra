use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{DomainError, HttpUrl, Title};

/// Reference to an addon the user installed from a URL they provided.
///
/// The URL is the credential: addon configuration (tokens, account keys)
/// travels inside it. `Debug` and `Display` therefore render only the
/// masked origin, and the raw value is reachable solely through
/// [`AddonRef::expose_url`] at the point of use. Serialization keeps the
/// raw URL because the install must survive a restart.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AddonRef {
    url: HttpUrl,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<Title>,
}

impl AddonRef {
    /// Install reference from a user-provided manifest URL.
    pub fn new(url: &str) -> Result<Self, DomainError> {
        Ok(Self {
            url: HttpUrl::parse(url)?,
            name: None,
        })
    }

    /// Attach the display name learned from the manifest.
    #[must_use]
    pub fn with_name(mut self, name: Option<Title>) -> Self {
        self.name = name;
        self
    }

    /// Masked URL, safe for logs and UI.
    #[must_use]
    pub fn masked_url(&self) -> String {
        self.url.masked()
    }

    /// Raw URL, secret included. Keep it out of logs.
    #[must_use]
    pub fn expose_url(&self) -> &str {
        self.url.expose()
    }

    /// Display name from the manifest, if known yet.
    #[must_use]
    pub fn name(&self) -> Option<&Title> {
        self.name.as_ref()
    }
}

impl fmt::Debug for AddonRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddonRef")
            .field("url", &self.masked_url())
            .field("name", &self.name)
            .finish()
    }
}

impl fmt::Display for AddonRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name} ({})", self.masked_url()),
            None => f.write_str(&self.masked_url()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_renders() {
        let addon = AddonRef::new(
            "https://addons.example.com/SECRETTOKEN/config/manifest.json?key=SECRET2",
        )
        .unwrap()
        .with_name(Some(Title::new("Example").unwrap()));
        for rendered in [format!("{addon:?}"), format!("{addon}"), addon.masked_url()] {
            assert!(!rendered.contains("SECRET"), "{rendered}");
        }
        assert_eq!(
            addon.masked_url(),
            "https://addons.example.com/…/manifest.json"
        );
        assert!(addon.expose_url().contains("SECRETTOKEN"));
    }

    #[test]
    fn rejects_non_http_and_roundtrips() {
        assert!(AddonRef::new("file:///etc/passwd").is_err());
        assert!(AddonRef::new("not a url").is_err());
        let addon = AddonRef::new("https://example.com/manifest.json").unwrap();
        let json = serde_json::to_string(&addon).unwrap();
        assert_eq!(serde_json::from_str::<AddonRef>(&json).unwrap(), addon);
    }
}
