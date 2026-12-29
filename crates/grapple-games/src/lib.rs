//! Games published on grapple: grapple installs, updates and starts them itself.
//!
//! * [`catalogue`]: the games this grapple knows, each with its list's address and public keys.
//! * [`list`]: the signed list (`desiri.json`) and the file list of one build; everything in them is checked here.
//! * [`engine`]: downloads only the pieces that are new, builds the new version next to the old one, switches over.
//! * [`installed`]: what is on disk (`current.json`), starting details, clean-up, uninstall.
//! * [`link`]: the loopback connection between grapple and the running game.
//! * [`publish`]: the other side, behind the `grapple-publish` program: cut a build, sign the list, check both.

pub mod catalogue;
pub mod engine;
pub mod error;
pub mod installed;
pub mod link;
pub mod list;
pub mod publish;

pub use catalogue::CatalogueGame;
pub use error::{Error, Result};
