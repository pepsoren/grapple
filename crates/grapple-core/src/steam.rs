//! Where Steam is, and which kind of Steam: the distribution's own, the Flatpak or the Snap. The scanner reads its
//! folder and the launcher starts its command, so both ask here and always mean the same one.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamKind {
    #[default]
    Native,
    Flatpak,
    Snap,
}

const FLATPAK_HOME: &str = ".var/app/com.valvesoftware.Steam";
const SNAP_HOME: &str = "snap/steam/common";

impl SteamKind {
    /// What Steam sees as the home folder: its `.steam` folder (pid file, command pipe) is in there.
    pub fn home(self, home: &Path) -> PathBuf {
        match self {
            SteamKind::Native => home.to_path_buf(),
            SteamKind::Flatpak => home.join(FLATPAK_HOME),
            SteamKind::Snap => home.join(SNAP_HOME),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamInstall {
    /// The folder with `appcache/` and `steamapps/`.
    pub root: PathBuf,
    pub kind: SteamKind,
}

/// The Steam of this computer.
#[cfg(not(windows))]
pub fn find() -> Option<SteamInstall> {
    find_in(&crate::dirs::home(), &crate::dirs::data_home())
}

/// The Steam of this computer (from the registry).
#[cfg(windows)]
pub fn find() -> Option<SteamInstall> {
    let root = crate::winreg::steam_dir().filter(|p| is_steam(p))?;
    Some(SteamInstall { root, kind: SteamKind::Native })
}

fn is_steam(p: &Path) -> bool {
    p.join("steamapps").is_dir() || p.join("appcache").is_dir()
}

/// The usual places under `home` (and `data`, `~/.local/share`), the distribution's own Steam first.
pub fn find_in(home: &Path, data: &Path) -> Option<SteamInstall> {
    let root = [
        data.join("Steam"),
        home.join(".steam/steam"),
        home.join(".steam/root"),
        home.join(FLATPAK_HOME).join(".local/share/Steam"),
        home.join(SNAP_HOME).join(".local/share/Steam"),
    ]
    .into_iter()
    .find(|p| is_steam(p))?;
    // Some people link the usual place to the Flatpak's folder: it is still the Flatpak that has to start.
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let kind = [SteamKind::Flatpak, SteamKind::Snap]
        .into_iter()
        .find(|k| real(&root).starts_with(real(&k.home(home))))
        .unwrap_or_default();
    Some(SteamInstall { root, kind })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_each_kind_of_steam() {
        for (dir, kind) in [
            (".local/share/Steam", SteamKind::Native),
            (".steam/root", SteamKind::Native),
            (".var/app/com.valvesoftware.Steam/.local/share/Steam", SteamKind::Flatpak),
            ("snap/steam/common/.local/share/Steam", SteamKind::Snap),
        ] {
            let home = tempfile::tempdir().unwrap();
            let find = || find_in(home.path(), &home.path().join(".local/share"));
            assert_eq!(find(), None);
            std::fs::create_dir_all(home.path().join(dir).join("steamapps")).unwrap();
            assert_eq!(find(), Some(SteamInstall { root: home.path().join(dir), kind }));
        }
        let home = Path::new("/home/x");
        assert_eq!(SteamKind::Native.home(home), home);
        assert_eq!(SteamKind::Flatpak.home(home), Path::new("/home/x/.var/app/com.valvesoftware.Steam"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_flatpaks_folder_is_the_flatpak() {
        let home = tempfile::tempdir().unwrap();
        let real = home.path().join(FLATPAK_HOME).join(".local/share/Steam");
        std::fs::create_dir_all(real.join("steamapps")).unwrap();
        std::fs::create_dir_all(home.path().join(".local/share")).unwrap();
        std::os::unix::fs::symlink(&real, home.path().join(".local/share/Steam")).unwrap();
        assert_eq!(find_in(home.path(), &home.path().join(".local/share")).unwrap().kind, SteamKind::Flatpak);
    }
}
