//! Bootstrap token generation (kubeadm-compatible id.secret form).

use rand::Rng;

/// Generate `abcdef.0123456789abcdef` style bootstrap token.
pub fn generate_bootstrap_token() -> String {
    let mut rng = rand::thread_rng();
    let id: String = (0..6)
        .map(|_| {
            let idx = rng.gen_range(0..36u8);
            char::from_digit(idx as u32, 36).unwrap_or('a')
        })
        .collect();
    let secret: String = (0..16)
        .map(|_| {
            let idx = rng.gen_range(0..36u8);
            char::from_digit(idx as u32, 36).unwrap_or('a')
        })
        .collect();
    format!("{id}.{secret}")
}

pub fn split_token(token: &str) -> Option<(&str, &str)> {
    let (id, secret) = token.split_once('.')?;
    if id.len() == 6 && secret.len() == 16 {
        Some((id, secret))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_splits() {
        let token = generate_bootstrap_token();
        let (id, secret) = split_token(&token).unwrap();
        assert_eq!(id.len(), 6);
        assert_eq!(secret.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(secret.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn split_token_rejects_bad_shapes() {
        assert!(split_token("no-dot").is_none());
        assert!(split_token("short.0123456789abcdef").is_none());
        assert!(split_token("abcdef.short").is_none());
    }
}
