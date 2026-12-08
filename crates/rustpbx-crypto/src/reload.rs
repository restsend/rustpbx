//! Reload-time transition policy for the `[cipher.http]` section.
//!
//! Enabling encryption through a hot reload is safe (plaintext history keeps
//! decoding; new rows start encrypting). Disabling it through a reload is
//! not: identity decoding would surface every stored envelope as garbage in
//! the console. Disabling therefore requires a restart, and the reload
//! retains the previously effective section.

use crate::http::CipherHttpConfig;

/// Outcome of comparing the previously effective `[cipher.http]` with the
/// freshly loaded one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadDecision {
    /// Swap the reloadable handles to the freshly built ones.
    Adopt,
    /// Keep the previously effective handles; log the refusal at the call
    /// site.
    Retain,
}

pub fn reload_decision(
    old: Option<&CipherHttpConfig>,
    new: Option<&CipherHttpConfig>,
) -> ReloadDecision {
    match (old, new) {
        // Enabled -> disabled would orphan every stored envelope.
        (Some(_), None) => ReloadDecision::Retain,
        // Every other transition is safe: off->on starts encrypting, and
        // on->on (endpoint/token change) keeps decoding under the new
        // endpoint, which must serve the old keys too.
        _ => ReloadDecision::Adopt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(endpoint: &str) -> CipherHttpConfig {
        CipherHttpConfig {
            endpoint: endpoint.to_string(),
            token: None,
            timeout_ms: 2000,
        }
    }

    #[test]
    fn enabling_via_reload_is_adopted() {
        assert_eq!(
            reload_decision(None, Some(&cfg("http://kms/"))),
            ReloadDecision::Adopt
        );
    }

    #[test]
    fn endpoint_change_is_adopted() {
        assert_eq!(
            reload_decision(Some(&cfg("http://a/")), Some(&cfg("http://b/"))),
            ReloadDecision::Adopt
        );
    }

    #[test]
    fn off_to_off_is_a_noop_adopt() {
        assert_eq!(reload_decision(None, None), ReloadDecision::Adopt);
    }

    #[test]
    fn disabling_via_reload_is_retained() {
        assert_eq!(
            reload_decision(Some(&cfg("http://a/")), None),
            ReloadDecision::Retain
        );
    }
}
