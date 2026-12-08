//! Display masking for sensitive values (phone numbers, SIP URIs).
//!
//! Masking is a presentation policy, independent of the storage cipher: it
//! applies to plaintext deployments just the same, so bulk reads never
//! surface full numbers. The single plaintext exit is the reveal endpoint
//! (console), which is permission-gated, rate-limited and audited.

/// Default masking rules. Deliberately a concrete struct — there is exactly
/// one rule set; extract a trait when a second rule set actually appears.
pub struct DefaultMasker;

/// Mask a display value. Shape detection order:
///
/// 1. compound forms (`"Name" <sip:u@h>`, `sip:u@h`, `tel:u`) — only the
///    digit runs inside the userinfo are masked, host/display name stay;
/// 2. bare numbers (`+` optional, all digits): 11 digits starting with `1`
///    (CN mobile) keep the first 3 and last 4; other numbers of 7+ digits
///    keep the first 3 and last 2; shorter values (internal extensions)
///    pass through unchanged.
impl DefaultMasker {
    pub fn mask(&self, value: &str) -> String {
        let lower = value.to_ascii_lowercase();
        if lower.contains("sip:") || lower.contains("tel:") {
            return Self::mask_digit_runs(value);
        }
        let trimmed = value.trim();
        let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return Self::mask_number(trimmed);
        }
        value.to_string()
    }

    /// CN mobile: keep first 3 and last 4; other numbers of 7+ digits: keep
    /// first 3 and last 2; 6 digits or fewer (internal extensions): pass
    /// through.
    fn mask_number(value: &str) -> String {
        let digits = value.strip_prefix('+').unwrap_or(value);
        let n = digits.chars().count();
        if n < 7 {
            return value.to_string();
        }
        if n == 11 && digits.starts_with('1') {
            format!("{}****{}", &digits[..3], &digits[7..])
        } else {
            let head = 3;
            let tail = 2;
            format!(
                "{}{}{}",
                &digits[..head],
                "*".repeat(n - head - tail),
                &digits[n - tail..]
            )
        }
    }

    /// Mask every digit run of 7+ digits inside the string (userinfo of a
    /// URI, phone-context parameters); short runs and non-digits stay.
    fn mask_digit_runs(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut run = String::new();
        for ch in value.chars() {
            if ch.is_ascii_digit() {
                run.push(ch);
            } else {
                if !run.is_empty() {
                    out.push_str(&Self::mask_number(&run));
                    run.clear();
                }
                out.push(ch);
            }
        }
        if !run.is_empty() {
            out.push_str(&Self::mask_number(&run));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::DefaultMasker;

    #[test]
    fn cn_mobile_keeps_first_three_and_last_four() {
        assert_eq!(DefaultMasker.mask("13812348000"), "138****8000");
    }

    #[test]
    fn other_long_numbers_keep_first_three_and_last_two() {
        assert_eq!(DefaultMasker.mask("01062758800"), "010******00");
    }

    #[test]
    fn plus_prefixed_numbers_are_masked() {
        assert_eq!(DefaultMasker.mask("+8613812348000"), "861********00");
    }

    #[test]
    fn internal_extensions_pass_through() {
        assert_eq!(DefaultMasker.mask("1001"), "1001");
        assert_eq!(DefaultMasker.mask("123456"), "123456");
    }

    #[test]
    fn sip_uri_masks_only_the_userinfo_digits() {
        assert_eq!(
            DefaultMasker.mask("sip:13812348000@pbx.example.com"),
            "sip:138****8000@pbx.example.com"
        );
        // Alpha user parts and short digit runs stay.
        assert_eq!(
            DefaultMasker.mask("sip:agent-001@pbx.example.com"),
            "sip:agent-001@pbx.example.com"
        );
    }

    #[test]
    fn tel_and_display_name_forms_are_masked() {
        assert_eq!(DefaultMasker.mask("tel:+8613812348000"), "tel:+861********00");
        assert_eq!(
            DefaultMasker.mask("\"Zhang San\" <sip:13812348000@pbx>"),
            "\"Zhang San\" <sip:138****8000@pbx>"
        );
    }

    #[test]
    fn non_number_values_pass_through() {
        assert_eq!(DefaultMasker.mask(""), "");
        assert_eq!(DefaultMasker.mask("Alice"), "Alice");
        assert_eq!(DefaultMasker.mask("sip:alice@pbx"), "sip:alice@pbx");
    }
}
