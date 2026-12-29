//! The pictures of grapple's own games. No store keeps them on the disk, so they are part of grapple and are written
//! to its data folder (`own-art/<slug>/`) once; from there they are served like any other game's.

use grapple_core::Art;
use std::path::Path;

/// `(file, contents)`; the name without its ending says which picture it is.
type Pictures = &'static [(&'static str, &'static [u8])];

const DESIRI: Pictures = &[
    ("cover.webp", include_bytes!("../own-art/desiri/cover.webp")),
    ("hero.webp", include_bytes!("../own-art/desiri/hero.webp")),
    ("logo.svg", include_bytes!("../own-art/desiri/logo.svg")),
    ("icon.webp", include_bytes!("../own-art/desiri/icon.webp")),
];

fn pictures(slug: &str) -> Pictures {
    match slug {
        "desiri" => DESIRI,
        _ => &[],
    }
}

/// The game's pictures in `dir/<slug>/`, written there when they are missing or from another grapple version. One that
/// cannot be written is left out.
pub fn art(dir: &Path, slug: &str) -> Art {
    let dir = dir.join(slug);
    let mut art = Art::default();
    for (name, bytes) in pictures(slug) {
        let file = dir.join(name);
        if std::fs::read(&file).map_or(true, |b| b != *bytes)
            && let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file, bytes))
        {
            tracing::warn!("{}: {e}", file.display());
            continue;
        }
        let place = match name.split('.').next() {
            Some("cover") => &mut art.cover,
            Some("hero") => &mut art.hero,
            Some("logo") => &mut art.logo,
            _ => &mut art.icon,
        };
        *place = Some(file);
    }
    art
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_game_has_its_pictures() {
        let tmp = tempfile::tempdir().unwrap();
        for g in grapple_games::catalogue::games() {
            let a = art(tmp.path(), g.slug);
            assert!([&a.cover, &a.hero, &a.logo, &a.icon].iter().all(|p| p.as_ref().is_some_and(|p| p.is_file())), "{}", g.slug);
        }
        assert_eq!(art(tmp.path(), "other"), Art::default());
    }

    #[test]
    fn an_old_picture_is_replaced_and_the_same_one_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = art(tmp.path(), "desiri").cover.unwrap();
        let at = std::fs::metadata(&cover).unwrap().modified().unwrap();
        art(tmp.path(), "desiri");
        assert_eq!(std::fs::metadata(&cover).unwrap().modified().unwrap(), at);
        std::fs::write(&cover, b"old").unwrap();
        art(tmp.path(), "desiri");
        assert_eq!(std::fs::read(&cover).unwrap(), DESIRI[0].1);
    }
}
