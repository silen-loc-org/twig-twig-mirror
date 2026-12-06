//! Actions secrets on a mirror repository. GitHub never accepts a secret's value in
//! the clear: the value is sealed to the repository's public key first, as a libsodium
//! sealed box, and only the ciphertext is sent.

use base64::Engine;
use dryoc::classic::crypto_box::{PublicKey, crypto_box_seal};
use dryoc::constants::CRYPTO_BOX_SEALBYTES;

/// GitHub's limit on the size of a secret's value, in bytes.
pub const MAX_VALUE_BYTES: usize = 48 * 1024;
/// GitHub's limit on the length of a secret's name.
const MAX_NAME_BYTES: usize = 255;

/// Seals `value` to a repository's public key. `public_key` is the base64 key GitHub
/// returned, and the result is the base64 ciphertext GitHub expects.
///
/// # Errors
///
/// Returns an error when the key is not a 32-byte base64 value, or the value is larger
/// than GitHub accepts. The error never includes the value.
pub fn seal_secret(value: &str, public_key: &str) -> Result<String, String> {
    if value.len() > MAX_VALUE_BYTES {
        return Err(format!(
            "The value is larger than GitHub's limit of {MAX_VALUE_BYTES} bytes"
        ));
    }
    let key = base64::engine::general_purpose::STANDARD
        .decode(public_key)
        .map_err(|_| "GitHub returned a public key that is not base64".to_string())?;
    let recipient: PublicKey = key
        .try_into()
        .map_err(|_| "GitHub returned a public key of the wrong length".to_string())?;

    let mut ciphertext = vec![0; value.len() + CRYPTO_BOX_SEALBYTES];
    crypto_box_seal(&mut ciphertext, value.as_bytes(), &recipient)
        .map_err(|error| format!("Failed to encrypt the secret: {error}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(ciphertext))
}

/// Whether `name` is a secret name GitHub accepts: letters, digits and underscores, not
/// starting with a digit or with `GITHUB_`.
pub fn is_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.to_ascii_uppercase().starts_with("GITHUB_")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use dryoc::classic::crypto_box::{crypto_box_keypair, crypto_box_seal_open};

    use super::*;

    fn encode(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn a_sealed_value_opens_only_with_the_repository_key() {
        let (public, secret) = crypto_box_keypair();
        let sealed = seal_secret("hunter2", &encode(&public)).unwrap();

        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(&sealed)
            .unwrap();
        let mut message = vec![0; ciphertext.len() - CRYPTO_BOX_SEALBYTES];
        crypto_box_seal_open(&mut message, &ciphertext, &public, &secret).unwrap();
        assert_eq!(message, b"hunter2");
        assert!(!sealed.contains("hunter2"), "the plain value is never sent");
    }

    #[test]
    fn a_key_of_the_wrong_length_or_encoding_is_refused() {
        assert!(seal_secret("value", &encode(&[0; 16])).is_err());
        assert!(seal_secret("value", "not base64!").is_err());
    }

    #[test]
    fn a_value_over_githubs_limit_is_refused_without_echoing_it() {
        let (public, _) = crypto_box_keypair();
        let too_long = "x".repeat(MAX_VALUE_BYTES + 1);
        let error = seal_secret(&too_long, &encode(&public)).unwrap_err();
        assert!(error.contains("limit"), "{error}");
        assert!(!error.contains("xxxx"), "{error}");
    }

    #[test]
    fn secret_names_follow_githubs_rules() {
        assert!(is_secret_name("DEPLOY_KEY"));
        assert!(is_secret_name("_private2"));
        assert!(!is_secret_name(""));
        assert!(!is_secret_name("2fast"));
        assert!(!is_secret_name("github_token"));
        assert!(!is_secret_name("GITHUB_TOKEN"));
        assert!(!is_secret_name("with space"));
        assert!(!is_secret_name("dash-name"));
        assert!(!is_secret_name(&"A".repeat(256)));
    }
}
