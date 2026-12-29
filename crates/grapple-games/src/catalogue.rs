//! The games grapple can install and update itself: a fixed list in the code. A new game is a grapple release.

use crate::error::{Error, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::VerifyingKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogueGame {
    /// `grapple:<slug>`, and the `game` field of its list.
    pub slug: &'static str,
    pub name: &'static str,
    /// Its folder in the games folder.
    pub folder: &'static str,
    /// Address of the signed list; the signature (`<list>.sig`) and the other files are next to it.
    pub list_url: &'static str,
    /// Base64 Ed25519 public keys that may sign the list: the one in use and a spare for a lost key.
    pub keys: &'static [&'static str],
}

/// A game without an address or keys is not offered.
const GAMES: &[CatalogueGame] = &[CatalogueGame {
    slug: "desiri",
    name: "Desiri",
    folder: "Desiri",
    list_url: "https://github.com/pepsoren/desiri/releases/latest/download/desiri.json",
    keys: &["E5vPkEpvTbWMlSlGXNrpgof8aIwBaES4SsDTOZw20Qk=", "p7f/2APISEwpyrbShGy6egGl/cjUqvktbd8/Nc5nI0w="],
}];

/// The games that can be installed.
pub fn games() -> impl Iterator<Item = &'static CatalogueGame> {
    GAMES.iter().filter(|g| !g.list_url.is_empty() && !g.keys.is_empty())
}

pub fn find(slug: &str) -> Option<&'static CatalogueGame> {
    games().find(|g| g.slug == slug)
}

impl CatalogueGame {
    pub fn public_keys(&self) -> Result<Vec<VerifyingKey>> {
        self.keys.iter().map(|k| public_key(k)).collect()
    }
}

pub fn public_key(text: &str) -> Result<VerifyingKey> {
    let bad = || Error::Invalid("not an Ed25519 public key".into());
    let raw: [u8; 32] = STANDARD.decode(text.trim()).map_err(|_| bad())?.try_into().map_err(|_| bad())?;
    let key = VerifyingKey::from_bytes(&raw).map_err(|_| bad())?;
    if key.is_weak() { Err(bad()) } else { Ok(key) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalogue_is_sound() {
        for g in GAMES {
            assert!(!g.slug.is_empty() && g.slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{}", g.slug);
            assert!(crate::list::file_name(g.folder), "{}", g.folder);
            assert_eq!(g.keys.len(), g.public_keys().unwrap().len());
        }
        for g in games() {
            assert!(g.list_url.starts_with("https://github.com/"), "{}", g.list_url);
        }
    }

    #[test]
    fn a_game_without_keys_is_not_offered() {
        assert!(GAMES.iter().filter(|g| g.keys.is_empty()).all(|g| find(g.slug).is_none()));
    }
}
