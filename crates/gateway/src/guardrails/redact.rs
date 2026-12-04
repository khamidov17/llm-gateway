//! PII detection and redaction: emails, phone numbers, card numbers (Luhn),
//! IBANs (mod 97) and API-key-like secrets.

use regex::Regex;
use std::sync::OnceLock;

struct Patterns {
    email: Regex,
    iban: Regex,
    card: Regex,
    phone_intl: Regex,
    phone_us: Regex,
    api_keys: Vec<Regex>,
    long_token: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        email: Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)*\.[A-Za-z]{2,}")
            .unwrap(),
        iban: Regex::new(r"\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,3})?\b").unwrap(),
        card: Regex::new(r"\b\d(?:[ -]?\d){12,18}\b").unwrap(),
        phone_intl: Regex::new(r"\+\d[\d ().\-]{7,17}\d").unwrap(),
        phone_us: Regex::new(r"(?:\(\d{3}\) ?|\b\d{3}[ .\-])\d{3}[ .\-]\d{4}\b").unwrap(),
        api_keys: vec![
            Regex::new(r"\b(?:sk|pk|rk)-[A-Za-z0-9_\-]{16,}\b").unwrap(),
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
            Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{30,}\b").unwrap(),
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9\-]{10,}\b").unwrap(),
            Regex::new(r"\bAIza[0-9A-Za-z_\-]{35}\b").unwrap(),
            Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-]{20,}").unwrap(),
        ],
        long_token: Regex::new(r"\b[A-Za-z0-9_\-]{32,}\b").unwrap(),
    })
}

/// Luhn checksum over the digits of `s` (non-digits ignored).
pub fn luhn_valid(s: &str) -> bool {
    let digits: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                let x = d * 2;
                if x > 9 {
                    x - 9
                } else {
                    x
                }
            } else {
                d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// IBAN mod-97 check.
pub fn iban_valid(s: &str) -> bool {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !(15..=34).contains(&s.len()) {
        return false;
    }
    let rearranged = format!("{}{}", &s[4..], &s[..4]);
    let mut rem: u32 = 0;
    for c in rearranged.chars() {
        let v = match c {
            '0'..='9' => c.to_digit(10).unwrap(),
            'A'..='Z' => c as u32 - 'A' as u32 + 10,
            _ => return false,
        };
        rem = if v >= 10 {
            (rem * 100 + v) % 97
        } else {
            (rem * 10 + v) % 97
        };
    }
    rem == 1
}

fn replace_with<F: Fn(&str) -> bool>(
    re: &Regex,
    text: &str,
    label: &str,
    ok: F,
    hits: &mut Vec<&'static str>,
    kind: &'static str,
) -> String {
    re.replace_all(text, |c: &regex::Captures| {
        let m = &c[0];
        if ok(m) {
            hits.push(kind);
            label.to_string()
        } else {
            m.to_string()
        }
    })
    .into_owned()
}

/// Redacts PII. Returns the masked text and the kinds of PII found.
pub fn redact(text: &str) -> (String, Vec<&'static str>) {
    let p = patterns();
    let mut hits = Vec::new();
    let mut t = text.to_string();
    for re in &p.api_keys {
        t = replace_with(re, &t, "[API_KEY]", |_| true, &mut hits, "api_key");
    }
    t = replace_with(
        &p.long_token,
        &t,
        "[API_KEY]",
        |m| m.chars().any(|c| c.is_ascii_digit()) && m.chars().any(|c| c.is_ascii_alphabetic()),
        &mut hits,
        "api_key",
    );
    t = replace_with(&p.email, &t, "[EMAIL]", |_| true, &mut hits, "email");
    t = replace_with(&p.iban, &t, "[IBAN]", iban_valid, &mut hits, "iban");
    t = replace_with(&p.card, &t, "[CARD]", luhn_valid, &mut hits, "card");
    t = replace_with(
        &p.phone_intl,
        &t,
        "[PHONE]",
        |m| m.chars().filter(char::is_ascii_digit).count() >= 8,
        &mut hits,
        "phone",
    );
    t = replace_with(&p.phone_us, &t, "[PHONE]", |_| true, &mut hits, "phone");
    (t, hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luhn() {
        assert!(luhn_valid("4111 1111 1111 1111"));
        assert!(luhn_valid("5500-0000-0000-0004"));
        assert!(!luhn_valid("4111 1111 1111 1112"));
        assert!(!luhn_valid("1234"));
    }

    #[test]
    fn iban() {
        assert!(iban_valid("GB82 WEST 1234 5698 7654 32"));
        assert!(!iban_valid("GB82 WEST 1234 5698 7654 33"));
    }

    #[test]
    fn redacts_card_only_when_luhn_valid() {
        let (t, h) = redact("pay 4111 1111 1111 1111 now");
        assert_eq!(t, "pay [CARD] now");
        assert_eq!(h, vec!["card"]);
        let (t, h) = redact("order id 4111 1111 1111 1112");
        assert_eq!(t, "order id 4111 1111 1111 1112");
        assert!(h.is_empty());
    }

    #[test]
    fn redacts_email_phone_iban_keys() {
        let (t, _) =
            redact("mail bob.smith+x@example.co.uk or call +44 20 7946 0958 or (415) 555-2671");
        assert_eq!(t, "mail [EMAIL] or call [PHONE] or [PHONE]");
        let (t, _) = redact("iban GB82 WEST 1234 5698 7654 32 ok");
        assert_eq!(t, "iban [IBAN] ok");
        let (t, h) = redact("key sk-abcdefghijklmnop1234567890 and AKIAABCDEFGHIJKLMNOP");
        assert_eq!(t, "key [API_KEY] and [API_KEY]");
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn leaves_plain_text() {
        let s = "The year 2024 had 365 days; call me maybe. version 1.2.3";
        assert_eq!(redact(s).0, s);
    }
}
