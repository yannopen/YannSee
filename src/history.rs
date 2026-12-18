//! Reading history of comic archives: last page read in each album, to offer resuming there.
//!
//! `history.txt` in `%APPDATA%\YannSee`: one line per album, most recent first:
//! `<album> <page>`. The album is a hash of its file name (FNV-1a 64, hex), never the name
//! itself: the file does not show what was read. The page is in clear, from 1. Keyed by file
//! name, not path: a moved or renamed folder keeps its history.

use std::path::Path;

use crate::platform;

const FILE: &str = "history.txt";
/// Albums kept (the oldest are dropped).
const MAX_ALBUMS: usize = 2000;

/// Hash of an album's file name (lowercase), 16 hex digits.
pub fn album_key(archive: &Path) -> String {
    let name = archive.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Albums and their last page (1-based), most recent first.
#[derive(Default)]
pub struct History {
    entries: Vec<(String, u32)>,
}

impl History {
    /// Reads `history.txt` (a few KB; called when the first comic archive is opened).
    pub fn load() -> Self {
        Self::parse(&platform::read_user_file(FILE).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let entries = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| {
                let (key, page) = l.trim().split_once(' ')?;
                let page = page.trim().parse::<u32>().ok().filter(|p| *p >= 1)?;
                (key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (key.to_string(), page))
            })
            .take(MAX_ALBUMS)
            .collect();
        Self { entries }
    }

    fn to_text(&self) -> String {
        let mut s = String::from("# YannSee : dernière page lue des BD (nom de l'album haché, page)\n");
        for (k, p) in &self.entries {
            s.push_str(&format!("{k} {p}\n"));
        }
        s
    }

    /// Last page read (1-based) of an album.
    pub fn page(&self, archive: &Path) -> Option<u32> {
        let key = album_key(archive);
        self.entries.iter().find(|(k, _)| *k == key).map(|(_, p)| *p)
    }

    /// Records the last page read (1-based); the album becomes the most recent.
    pub fn record(&mut self, archive: &Path, page: u32) {
        let key = album_key(archive);
        self.entries.retain(|(k, _)| *k != key);
        self.entries.insert(0, (key, page));
        self.entries.truncate(MAX_ALBUMS);
    }

    /// Writes `history.txt` (atomic).
    pub fn save(&self) -> std::io::Result<()> {
        platform::write_user_file(FILE, &self.to_text()).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_hides_names_and_keeps_pages() {
        let (a, b) = (Path::new(r"C:\BD\Tome 1.cbr"), Path::new(r"D:\autre\Tome 2.cbz"));
        let mut h = History::default();
        h.record(a, 12);
        h.record(b, 3);
        h.record(a, 14);
        let text = h.to_text();
        assert!(!text.contains("Tome"));
        let h = History::parse(&text);
        assert_eq!(h.page(a), Some(14));
        assert_eq!(h.page(b), Some(3));
        // Same file name elsewhere, other case: same album.
        assert_eq!(h.page(Path::new(r"E:\x\tome 1.CBR")), Some(14));
        assert_eq!(h.entries[0].0, album_key(a)); // most recent first
        assert_eq!(h.page(Path::new(r"C:\BD\Tome 3.cbr")), None);
    }
}
