//! Phonebook addon configuration (`[addons.phonebook]` in the main config).

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Settings for the remote phonebook endpoint.
///
/// ```toml
/// [proxy]
/// addons = ["phonebook"]
///
/// [addons.phonebook]
/// path = "/phonebook"            # default
/// sip_auth = true                # HTTP Basic auth with extension SIP credentials
/// allowed_ips = ["10.0.0.0/8"]   # optional ACL for every request
/// tokens = ["long-random-token"] # optional, only honoured from allowed_ips
/// require_tls = false            # refuse plain HTTP when true
///
/// [[addons.phonebook.contacts]]  # optional extra entries (reception, fax …)
/// name = "Reception"
/// number = "03023125000"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct PhonebookConfig {
    /// Base path the endpoint is mounted at.
    pub path: String,
    /// Accept HTTP Basic auth with an extension's SIP username and password.
    pub sip_auth: bool,
    /// Static tokens accepted via `?token=` or a `/t/<token>/` path prefix.
    /// Honoured only when `allowed_ips` is non-empty and the client is in it.
    pub tokens: Vec<String>,
    /// Client networks allowed to fetch the phonebook at all (CIDR or plain
    /// IP). Empty = no IP restriction (credentials still required).
    pub allowed_ips: Vec<String>,
    /// Reject requests that did not arrive over HTTPS.
    pub require_tls: bool,
    /// List extensions whose login is disabled too.
    pub include_disabled: bool,
    /// Extra static entries appended to the extension list.
    pub contacts: Vec<PhonebookContact>,
    /// Title shown by phones that display one (Snom).
    pub title: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PhonebookContact {
    pub name: String,
    pub number: String,
}

impl Default for PhonebookConfig {
    fn default() -> Self {
        Self {
            path: "/phonebook".to_string(),
            sip_auth: true,
            tokens: Vec::new(),
            allowed_ips: Vec::new(),
            require_tls: false,
            include_disabled: false,
            contacts: Vec::new(),
            title: "Phonebook".to_string(),
        }
    }
}

impl PhonebookConfig {
    pub fn from_toml(value: Option<&toml::Value>) -> anyhow::Result<Self> {
        match value {
            Some(v) => Ok(v.clone().try_into()?),
            None => Ok(Self::default()),
        }
    }

    /// Base path without a trailing slash, always starting with `/`.
    pub fn base_path(&self) -> String {
        let trimmed = self.path.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            "/phonebook".to_string()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        }
    }

    /// Parsed `allowed_ips`. Unparsable entries are reported and skipped, so
    /// a typo narrows access instead of silently opening it.
    pub fn parsed_networks(&self) -> (Vec<IpNet>, Vec<String>) {
        let mut nets = Vec::new();
        let mut invalid = Vec::new();
        for raw in &self.allowed_ips {
            let raw = raw.trim();
            if let Ok(net) = raw.parse::<IpNet>() {
                nets.push(net);
            } else if let Ok(ip) = raw.parse::<IpAddr>() {
                nets.push(IpNet::from(ip));
            } else {
                invalid.push(raw.to_string());
            }
        }
        (nets, invalid)
    }

    /// Tokens worth accepting: non-empty and at least 16 characters, so a
    /// placeholder like `"changeme"` cannot unlock the directory.
    pub fn usable_tokens(&self) -> Vec<String> {
        self.tokens
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| t.len() >= MIN_TOKEN_LEN)
            .collect()
    }
}

pub const MIN_TOKEN_LEN: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_require_sip_auth_and_no_tokens() {
        let cfg = PhonebookConfig::from_toml(None).unwrap();
        assert!(cfg.sip_auth);
        assert!(cfg.tokens.is_empty());
        assert_eq!(cfg.base_path(), "/phonebook");
    }

    #[test]
    fn parses_section_and_normalises_path() {
        let value: toml::Value = toml::from_str(
            r#"
            path = "dir/"
            tokens = ["short", "0123456789abcdef"]
            allowed_ips = ["192.168.1.0/24", "10.0.0.5", "not-an-ip"]
            [[contacts]]
            name = "Reception"
            number = "100"
            "#,
        )
        .unwrap();
        let cfg = PhonebookConfig::from_toml(Some(&value)).unwrap();
        assert_eq!(cfg.base_path(), "/dir");
        assert_eq!(cfg.usable_tokens(), vec!["0123456789abcdef".to_string()]);
        let (nets, invalid) = cfg.parsed_networks();
        assert_eq!(nets.len(), 2);
        assert_eq!(invalid, vec!["not-an-ip".to_string()]);
        assert_eq!(cfg.contacts[0].number, "100");
    }
}
