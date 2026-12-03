//! Per-run bearer token: 256 random bits, never persisted, never logged.

use subtle::ConstantTimeEq;

const TOKEN_BYTES: usize = 32;

/// 256-bit capability for one dashboard run, hex encoded (64 chars).
pub struct RunToken(String);

#[derive(Debug, thiserror::Error)]
#[error("operating system randomness unavailable")]
pub struct TokenError;

impl RunToken {
    pub fn generate() -> Result<Self, TokenError> {
        let mut raw = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut raw).map_err(|_| TokenError)?;
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self(hex))
    }

    /// For printing the launch URL once. Callers must not log it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison. The length is public (always 64), so a length
    /// mismatch returns early without leaking anything about the secret.
    pub fn matches(&self, presented: &[u8]) -> bool {
        let expected = self.0.as_bytes();
        expected.len() == presented.len() && bool::from(expected.ct_eq(presented))
    }
}

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunToken(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_256_bits_of_lower_hex() {
        let t = RunToken::generate().expect("rng");
        assert_eq!(t.expose().len(), 64);
        assert!(t
            .expose()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    }

    #[test]
    fn tokens_differ_between_runs() {
        let a = RunToken::generate().expect("rng");
        let b = RunToken::generate().expect("rng");
        assert_ne!(a.expose(), b.expose());
    }

    #[test]
    fn matches_only_the_exact_token() {
        let t = RunToken::generate().expect("rng");
        let good = t.expose().to_string();
        assert!(t.matches(good.as_bytes()));
        assert!(!t.matches(b""));
        assert!(!t.matches(&good.as_bytes()[..63]));
        let mut bad = good.clone().into_bytes();
        bad[63] = if bad[63] == b'0' { b'1' } else { b'0' };
        assert!(!t.matches(&bad));
        assert!(!t.matches(format!("{good}0").as_bytes()));
    }

    #[test]
    fn debug_never_prints_the_token() {
        let t = RunToken::generate().expect("rng");
        assert!(!format!("{t:?}").contains(t.expose()));
    }
}
