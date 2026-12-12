//! Reversible byte and text encodings.

#[cfg(feature = "byte-encoding")]
pub mod binary_to_text;
pub mod decimal;
#[cfg(any(feature = "mnemonic", feature = "id"))]
pub(crate) mod english_words;
#[cfg(feature = "mnemonic")]
pub mod mnemonic;
pub mod percent;
