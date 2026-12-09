//! The server's recovery phrase (RFC-012): its 32-byte identity key as
//! 24 words of BIP-39's English list. The words are the key, written
//! down: they have no password. The server id is not in them; it is
//! shown beside them, and asked for on restore.
//!
//! A portable user's root phrase (the SDK's `portable.rs`) is 24 words of
//! the same list, and an app makes a root from any valid BIP-39 words
//! typed into it. So a server's words must never be valid BIP-39 words
//! (owner, 2026-12-08): they are packed as BIP-39 packs 32 bytes, 11 bits
//! a word, but the last word's eight checksum bits are BIP-39's checksum
//! XOR [`SERVER_CHECKSUM_FLIP`]. Every BIP-39 reader, the apps' included,
//! refuses a server's phrase as one whose words do not check out; and
//! this reader refuses a person's phrase, by name. Only the word list is
//! taken from `bip39`: no mnemonic, and no seed, is ever made here.

use bip39::Language;
use iroh::SecretKey;
use sha2::Digest as _;
use zeroize::Zeroizing;

/// How many words a phrase has.
pub const WORDS: usize = 24;

/// What a server's phrase XORs BIP-39's checksum byte with. Non-zero, so
/// a server's checksum never equals BIP-39's for the same bytes: neither
/// kind of phrase passes for the other. Fixed for good: changing it
/// makes every printed sheet unreadable.
const SERVER_CHECKSUM_FLIP: u8 = 0xA5;

/// Why typed words are not a server's key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhraseError {
    #[error("a server's recovery phrase has {WORDS} words, not {0}")]
    WordCount(usize),
    #[error("word {0} is not one a recovery phrase uses; check its spelling")]
    UnknownWord(usize),
    #[error("the words do not check out: one is wrong, or two are swapped")]
    Checksum,
    #[error(
        "this is a personal recovery phrase, not a server one: it belongs in an app, \
         not here"
    )]
    PersonalPhrase,
}

/// BIP-39's checksum byte of 32 bytes: the first byte of their SHA-256.
fn bip39_checksum(bytes: &[u8; 32]) -> u8 {
    sha2::Sha256::digest(bytes)[0]
}

/// `key`'s 24 words, in order.
pub fn words(key: &SecretKey) -> Zeroizing<Vec<String>> {
    let mut bits = Zeroizing::new([0u8; 33]);
    let bytes = Zeroizing::new(key.to_bytes());
    bits[..32].copy_from_slice(bytes.as_ref());
    bits[32] = bip39_checksum(&bytes) ^ SERVER_CHECKSUM_FLIP;
    let list = Language::English.word_list();
    Zeroizing::new(
        (0..WORDS)
            .map(|i| {
                let mut index = 0usize;
                for bit in i * 11..(i + 1) * 11 {
                    index = (index << 1) | usize::from((bits[bit / 8] >> (7 - bit % 8)) & 1);
                }
                list[index].to_owned()
            })
            .collect(),
    )
}

/// The key `phrase` writes down: words separated by any white space, in
/// any case.
pub fn key(phrase: &str) -> Result<SecretKey, PhraseError> {
    let lower = Zeroizing::new(phrase.to_lowercase());
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.len() != WORDS {
        return Err(PhraseError::WordCount(words.len()));
    }
    let mut bits = Zeroizing::new([0u8; 33]);
    for (i, word) in words.iter().enumerate() {
        let index = Language::English
            .find_word(word)
            .ok_or(PhraseError::UnknownWord(i + 1))?;
        for j in 0..11 {
            if index & (1 << (10 - j)) != 0 {
                let bit = i * 11 + j;
                bits[bit / 8] |= 1 << (7 - bit % 8);
            }
        }
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    bytes.copy_from_slice(&bits[..32]);
    let checksum = bip39_checksum(&bytes);
    if bits[32] == checksum ^ SERVER_CHECKSUM_FLIP {
        Ok(SecretKey::from_bytes(&bytes))
    } else if bits[32] == checksum {
        Err(PhraseError::PersonalPhrase)
    } else {
        Err(PhraseError::Checksum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_give_back_the_same_key() {
        let key_ = SecretKey::generate();
        let words = words(&key_);
        assert_eq!(words.len(), WORDS);
        let back = key(&words.join(" ")).unwrap();
        assert_eq!(back.to_bytes(), key_.to_bytes());
        assert_eq!(back.public(), key_.public());
    }

    #[test]
    fn typed_with_odd_spacing_and_case_they_are_the_same_words() {
        let key_ = SecretKey::generate();
        let typed = words(&key_).join("  \n").to_uppercase();
        assert_eq!(key(&typed).unwrap().public(), key_.public());
    }

    /// BIP-39's own test vector for 32 bytes of 0x7f: the first 23 words
    /// are BIP-39's packing; only the checksum in the last differs.
    #[test]
    fn the_words_are_bip39_s_packing_with_another_checksum() {
        let words = words(&SecretKey::from_bytes(&[0x7f; 32]));
        let bip39 = "legal winner thank year wave sausage worth useful legal winner thank \
                     year wave sausage worth useful legal winner thank year wave sausage \
                     worth title";
        let bip39: Vec<&str> = bip39.split_whitespace().collect();
        assert_eq!(words[..23], bip39[..23]);
        assert_ne!(words[23], bip39[23]);
        assert_eq!(
            key(&bip39.join(" ")).unwrap_err(),
            PhraseError::PersonalPhrase
        );
    }

    #[test]
    fn a_wrong_count_or_word_is_refused() {
        let words = words(&SecretKey::generate());
        assert!(matches!(
            key(&words[..12].join(" ")),
            Err(PhraseError::WordCount(12))
        ));
        let mut typo = words.to_vec();
        typo[4] = "spoolframe".into();
        assert!(matches!(
            key(&typo.join(" ")),
            Err(PhraseError::UnknownWord(5))
        ));
    }

    /// A word swapped for another of the list fails the checksum: it is
    /// not read as a different key.
    #[test]
    fn a_one_word_typo_is_refused() {
        let words = words(&SecretKey::from_bytes(&[0x42; 32]));
        let list = Language::English.word_list();
        let at = list.iter().position(|w| *w == words[2]).unwrap();
        let mut typo = words.to_vec();
        typo[2] = list[(at + 1) % list.len()].to_owned();
        assert_eq!(key(&typo.join(" ")).unwrap_err(), PhraseError::Checksum);
    }
}
