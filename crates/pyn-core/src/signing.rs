//! Commit signatures: whether a commit's SSH signature (git's `gpg.format=ssh`) verifies against a key an account
//! registered, and belongs to the account whose verified address is the committer email.

use pyn_object::{Algorithm, signed_payload};
use ssh_key::{HashAlg, PublicKey, SshSig};

use crate::access::ssh;
use crate::types::{Commit, UserId};

/// The namespace git signs commits in.
pub const GIT_NAMESPACE: &str = "git";

const SSH_ARMOR: &str = "-----BEGIN SSH SIGNATURE-----";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    Unsigned,
    /// Signed by a key `signer` registered, and the committer email is one of `signer`'s verified addresses.
    Verified {
        signer: UserId,
        fingerprint: String,
    },
    /// Signed, but not verified; `fingerprint` is the signing key's when the signature names one.
    Unverified {
        reason: UnverifiedReason,
        fingerprint: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedReason {
    /// Not an SSH signature (OpenPGP, X.509), an unknown algorithm or version, or the wrong signature header.
    UnsupportedFormat,
    /// Malformed, outside the `git` namespace, or not a signature of this commit's bytes.
    BadSignature,
    /// The signing key is not registered to any account.
    UnknownKey,
    /// The key's account does not hold the committer email as a verified address.
    EmailMismatch,
}

/// The signature check that needs no store: the signing key's fingerprint when the signature is good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureCheck {
    Unsigned,
    Good { fingerprint: String },
    Failed(Verification),
}

/// Checks `commit.raw`'s signature over its payload, with the key the signature itself names.
pub fn check_signature(commit: &Commit) -> SignatureCheck {
    let failed = |reason, fingerprint| {
        SignatureCheck::Failed(Verification::Unverified {
            reason,
            fingerprint,
        })
    };
    let Some((payload, armored)) = signed_payload(commit.id.algorithm(), &commit.raw) else {
        return match commit.signature {
            Some(_) => failed(UnverifiedReason::UnsupportedFormat, None),
            None => SignatureCheck::Unsigned,
        };
    };
    if !armored.trim_ascii_start().starts_with(SSH_ARMOR.as_bytes()) {
        return failed(UnverifiedReason::UnsupportedFormat, None);
    }
    let sig = match SshSig::from_pem(&armored) {
        Ok(sig) => sig,
        Err(e) => return failed(reason_for(&e), None),
    };
    let key = PublicKey::new(sig.public_key().clone(), "");
    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    if ssh::refusal(&key, false).is_some() {
        return failed(UnverifiedReason::BadSignature, Some(fingerprint));
    }
    match key.verify(GIT_NAMESPACE, &payload, &sig) {
        Ok(()) => SignatureCheck::Good { fingerprint },
        Err(e) => failed(reason_for(&e), Some(fingerprint)),
    }
}

fn reason_for(error: &ssh_key::Error) -> UnverifiedReason {
    use ssh_key::Error;
    let unsupported = match error {
        Error::AlgorithmUnknown | Error::AlgorithmUnsupported { .. } | Error::Version { .. } => {
            true
        }
        // The label error's type is not re-exported, so only its text identifies an unknown name.
        Error::Encoding(e) => e.to_string().starts_with("invalid label"),
        _ => false,
    };
    if unsupported {
        UnverifiedReason::UnsupportedFormat
    } else {
        UnverifiedReason::BadSignature
    }
}

/// The repository's object hash, which picks the header git verifies (`gpgsig` or `gpgsig-sha256`).
pub fn signature_header(algorithm: Algorithm) -> &'static str {
    match algorithm {
        Algorithm::Sha1 => "gpgsig",
        Algorithm::Sha256 => "gpgsig-sha256",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::Mpint;
    use ssh_key::public::RsaPublicKey;

    fn rsa_of(bits: usize) -> PublicKey {
        let mut n = vec![0xff; bits.div_ceil(8)];
        n[0] >>= n.len() * 8 - bits;
        let e = Mpint::from_bytes(&[1, 0, 1]).unwrap();
        PublicKey::from(RsaPublicKey::new(e, Mpint::from_bytes(&n).unwrap()).unwrap())
    }

    #[test]
    fn a_key_registered_under_the_old_floor_still_verifies() {
        for bits in [2041, 2044, 2047] {
            let key = rsa_of(bits);
            assert!(ssh::refusal(&key, true).is_some(), "{bits} at registration");
            assert!(ssh::refusal(&key, false).is_none(), "{bits} when verifying");
        }
        assert!(ssh::refusal(&rsa_of(2048), true).is_none());
        for bits in [1024, 2040] {
            assert!(ssh::refusal(&rsa_of(bits), false).is_some(), "{bits}");
        }
    }
}
