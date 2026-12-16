use zeroize::{Zeroize, ZeroizeOnDrop};

/// Credential received across the FFI boundary; zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SecretCredential(String);

impl SecretCredential {
    /// Creates a credential owned by the zeroizing FFI wrapper.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(value: String) -> Self {
        Self(value)
    }
}

impl SecretCredential {
    /// Returns the secret in a `Zeroizing` wrapper so the moved-out String is
    /// wiped when the caller drops it. `std::mem::take` alone would leave the
    /// plaintext in the extracted String untouched by the type's
    /// `ZeroizeOnDrop` (issue #1144).
    pub(crate) fn into_inner(mut self) -> zeroize::Zeroizing<String> {
        zeroize::Zeroizing::new(std::mem::take(&mut self.0))
    }
}

impl std::fmt::Debug for SecretCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

uniffi::custom_type!(SecretCredential, String, {
    lower: |v| v.0.clone(),
    try_lift: |v| Ok(SecretCredential(v)),
});
