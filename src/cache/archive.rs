//! Comic book archives (`.cbz` = ZIP, `.cbr` = RAR 4), browsed like a folder.
//!
//! The pages of an archive get virtual paths: `C:\BD\Tome 1.cbr\page01.jpg`. The cache and the
//! decoders handle them like any file (the extension picks the decoder); only the reading
//! (`read`) differs. The container is detected from its content, not its extension (many
//! `.cbr` are ZIP files). Nothing here runs unless an archive is opened.
//!
//! Solid RAR archives (one compressed stream for all pages): a page is decoded after the pages
//! before it, so pages decoded on the way are kept (bounded) for the next requests.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use super::rar::Unpack29;

pub const ARCHIVE_EXT: &[&str] = &["cbz", "cbr"];
/// Archive indexes kept in memory (the most recently used).
const MAX_INDEXES: usize = 4;
/// Pages decoded ahead in a solid archive, kept for the next requests.
const SOLID_KEEP_BYTES: usize = 256 << 20;

fn ext_lower(p: &Path) -> Option<String> {
    Some(p.extension()?.to_str()?.to_ascii_lowercase())
}

/// Comic book archive, by extension (no disk access).
pub fn is_archive(path: &Path) -> bool {
    ext_lower(path).is_some_and(|e| ARCHIVE_EXT.contains(&e.as_str()))
}

/// Virtual page path → (archive, entry name). Costs nothing for ordinary paths (extension test).
pub fn split(path: &Path) -> Option<(&Path, String)> {
    let archive = path.ancestors().skip(1).find(|a| is_archive(a))?;
    let entry = path.strip_prefix(archive).ok()?.to_string_lossy().replace('/', "\\");
    Some((archive, entry))
}

/// Page of an archive (virtual path)?
pub fn is_virtual(path: &Path) -> bool {
    split(path).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Container {
    Zip,
    Rar,
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    /// ZIP: offset of the local header; RAR: offset of the packed data.
    offset: u64,
    packed: u64,
    size: u64,
    crc: u32,
    /// ZIP: 0 stored, 8 deflate. RAR: 0x30 stored, 0x31-0x35 compressed.
    method: u16,
    /// RAR: continues the previous file's compressed stream.
    solid: bool,
    /// RAR: unpack version (29 for RAR 2.9 / 3.x / 4.x).
    version: u8,
}

struct SolidState {
    decoder: Option<Box<Unpack29>>,
    /// Index of the next entry the decoder can produce (continuing its stream).
    next: usize,
    /// Pages decoded on the way: (index, bytes), most recent last.
    kept: Vec<(usize, Arc<Vec<u8>>)>,
}

struct Index {
    container: Container,
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
    solid: Mutex<SolidState>,
}

/// Recently used archive indexes, most recent last.
type Indexes = Mutex<Vec<(PathBuf, Arc<Index>)>>;

fn indexes() -> &'static Indexes {
    static INDEXES: OnceLock<Indexes> = OnceLock::new();
    INDEXES.get_or_init(|| Mutex::new(Vec::new()))
}

fn index(archive: &Path) -> io::Result<Arc<Index>> {
    {
        let mut list = indexes().lock().unwrap();
        if let Some(i) = list.iter().position(|(p, _)| p == archive) {
            let item = list.remove(i);
            let idx = item.1.clone();
            list.push(item);
            return Ok(idx);
        }
    }
    let idx = Arc::new(build_index(archive)?);
    let mut list = indexes().lock().unwrap();
    list.push((archive.to_path_buf(), idx.clone()));
    if list.len() > MAX_INDEXES {
        list.remove(0);
    }
    Ok(idx)
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn build_index(archive: &Path) -> io::Result<Index> {
    let mut f = File::open(archive)?;
    let mut sig = [0u8; 8];
    let n = f.read(&mut sig)?;
    let sig = &sig[..n];
    let (container, entries) = if sig.starts_with(b"PK\x03\x04") || sig.starts_with(b"PK\x05\x06") {
        (Container::Zip, zip_entries(&mut f)?)
    } else if sig.starts_with(b"Rar!\x1a\x07\x00") {
        (Container::Rar, rar_entries(&mut f)?)
    } else if sig.starts_with(b"Rar!\x1a\x07\x01\x00") {
        return Err(bad("archive RAR5 non prise en charge (seul RAR 4 est lu)"));
    } else if sig.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return Err(bad("archive 7-Zip non prise en charge"));
    } else {
        return Err(bad("archive non reconnue (ni ZIP ni RAR)"));
    };
    let by_name = entries.iter().enumerate().map(|(i, e)| (e.name.to_lowercase(), i)).collect();
    Ok(Index {
        container,
        entries,
        by_name,
        solid: Mutex::new(SolidState { decoder: None, next: 0, kept: Vec::new() }),
    })
}

/// Normalised entry name: backslashes, no leading separator.
fn norm_name(name: &str) -> String {
    name.replace('/', "\\").trim_start_matches('\\').to_string()
}

/// Image pages of an archive as virtual paths, in natural order (`page2` before `page10`).
pub fn list(archive: &Path, is_image: impl Fn(&Path) -> bool) -> io::Result<Vec<PathBuf>> {
    let idx = index(archive)?;
    let mut names: Vec<&str> = idx
        .entries
        .iter()
        .map(|e| e.name.as_str())
        .filter(|n| is_image(Path::new(n)) && !is_archive(Path::new(n)))
        .collect();
    names.sort_by(|a, b| natord::compare_ignore_case(a, b));
    Ok(names.into_iter().map(|n| archive.join(n)).collect())
}

/// Contents of a page (virtual path).
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let (archive, name) = split(path).ok_or_else(|| bad("pas une page d'archive"))?;
    let idx = index(archive)?;
    let i = *idx.by_name.get(&name.to_lowercase()).ok_or_else(|| bad(format!("page absente de l'archive : {name}")))?;
    let data = match idx.container {
        Container::Zip => zip_read(archive, &idx.entries[i])?,
        Container::Rar => rar_read(archive, &idx, i)?,
    };
    Ok(Arc::try_unwrap(data).unwrap_or_else(|a| (*a).clone()))
}

fn read_at(f: &mut File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

fn check_crc(e: &Entry, data: &[u8]) -> io::Result<()> {
    if crc32fast::hash(data) != e.crc {
        return Err(bad(format!("page corrompue ou mal décodée (CRC) : {}", e.name)));
    }
    Ok(())
}

// --- ZIP ------------------------------------------------------------------------------------

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn zip_entries(f: &mut File) -> io::Result<Vec<Entry>> {
    let size = f.seek(SeekFrom::End(0))?;
    // End of central directory: last 22 bytes + up to 64 KB of comment.
    let tail_len = size.min(22 + 65535);
    let tail = read_at(f, size - tail_len, tail_len)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| le32(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| bad("ZIP : fin d'archive introuvable"))?;
    let count = le16(&tail, eocd + 10) as usize;
    let cd_size = le32(&tail, eocd + 12) as u64;
    let cd_offset = le32(&tail, eocd + 16) as u64;
    if cd_offset == 0xFFFF_FFFF || count == 0xFFFF {
        return Err(bad("ZIP64 non pris en charge"));
    }
    let cd = read_at(f, cd_offset, cd_size)?;
    let mut entries = Vec::with_capacity(count);
    let mut p = 0;
    while p + 46 <= cd.len() && le32(&cd, p) == 0x0201_4b50 {
        let flags = le16(&cd, p + 8);
        let method = le16(&cd, p + 10);
        let crc = le32(&cd, p + 16);
        let packed = le32(&cd, p + 20) as u64;
        let size = le32(&cd, p + 24) as u64;
        let (nlen, xlen, clen) = (le16(&cd, p + 28) as usize, le16(&cd, p + 30) as usize, le16(&cd, p + 32) as usize);
        let offset = le32(&cd, p + 42) as u64;
        let raw = cd.get(p + 46..p + 46 + nlen).ok_or_else(|| bad("ZIP : répertoire tronqué"))?;
        let name = if flags & 0x800 != 0 { String::from_utf8_lossy(raw).into_owned() } else { cp850(raw) };
        if !name.ends_with('/') && flags & 1 == 0 {
            entries.push(Entry { name: norm_name(&name), offset, packed, size, crc, method, solid: false, version: 0 });
        }
        p += 46 + nlen + xlen + clen;
    }
    Ok(entries)
}

/// Upper half (0x80-0xFF) of code page 850, the DOS code page of Western European Windows,
/// used for names by old RAR archives and by ZIP files without the UTF-8 flag.
const CP850_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜø£Ø×ƒáíóúñÑªº¿®¬½¼¡«»░▒▓│┤ÁÂÀ©╣║╗╝¢¥┐└┴┬├─┼ãÃ╚╔╩╦╠═╬¤ðÐÊËÈıÍÎÏ┘┌█▄¦Ì▀ÓßÔÒõÕµþÞÚÛÙýÝ¯´\u{ad}±‗¾¶§÷¸°¨·¹³²■\u{a0}";

/// Name in the DOS code page (CP850) → text.
fn cp850(raw: &[u8]) -> String {
    raw.iter()
        .map(|&b| if b < 0x80 { b as char } else { CP850_HIGH.chars().nth(b as usize - 0x80).unwrap_or('?') })
        .collect()
}

fn zip_read(archive: &Path, e: &Entry) -> io::Result<Arc<Vec<u8>>> {
    let mut f = File::open(archive)?;
    let local = read_at(&mut f, e.offset, 30)?;
    if le32(&local, 0) != 0x0403_4b50 {
        return Err(bad("ZIP : en-tête local invalide"));
    }
    let data_offset = e.offset + 30 + le16(&local, 26) as u64 + le16(&local, 28) as u64;
    let raw = read_at(&mut f, data_offset, e.packed)?;
    let data = match e.method {
        0 => raw,
        8 => miniz_oxide::inflate::decompress_to_vec_with_limit(&raw, e.size as usize + 1)
            .map_err(|_| bad(format!("ZIP : page illisible (deflate) : {}", e.name)))?,
        m => return Err(bad(format!("ZIP : méthode de compression {m} non prise en charge"))),
    };
    check_crc(e, &data)?;
    Ok(Arc::new(data))
}

// --- RAR 4 ----------------------------------------------------------------------------------

fn rar_entries(f: &mut File) -> io::Result<Vec<Entry>> {
    let size = f.seek(SeekFrom::End(0))?;
    let mut entries = Vec::new();
    let mut pos = 7u64;
    while pos + 7 <= size {
        let h = read_at(f, pos, 7)?;
        let (typ, flags, hsize) = (h[2], le16(&h, 3), le16(&h, 5) as u64);
        if hsize < 7 {
            return Err(bad("RAR : en-tête invalide"));
        }
        let mut add = 0u64;
        match typ {
            0x73 => {
                if flags & 0x0080 != 0 {
                    return Err(bad("archive RAR chiffrée"));
                }
                if flags & 0x0001 != 0 {
                    return Err(bad("archive RAR en plusieurs volumes non prise en charge"));
                }
            }
            0x74 => {
                let hdr = read_at(f, pos, hsize)?;
                if hdr.len() < 32 {
                    return Err(bad("RAR : en-tête de fichier tronqué"));
                }
                let mut packed = le32(&hdr, 7) as u64;
                let mut unp = le32(&hdr, 11) as u64;
                let crc = le32(&hdr, 16);
                let version = hdr[24];
                let method = hdr[25] as u16;
                let nsize = le16(&hdr, 26) as usize;
                let mut np = 32;
                if flags & 0x0100 != 0 {
                    packed |= (le32(&hdr, 32) as u64) << 32;
                    unp |= (le32(&hdr, 36) as u64) << 32;
                    np = 40;
                }
                let raw = hdr.get(np..np + nsize).ok_or_else(|| bad("RAR : nom tronqué"))?;
                add = packed;
                let dir = flags & 0x00E0 == 0x00E0;
                if flags & 0x0004 != 0 {
                    return Err(bad("archive RAR chiffrée"));
                }
                if flags & 0x0003 != 0 {
                    return Err(bad("archive RAR en plusieurs volumes non prise en charge"));
                }
                if !dir {
                    entries.push(Entry {
                        name: norm_name(&rar_name(raw, flags & 0x0200 != 0)),
                        offset: pos + hsize,
                        packed,
                        size: unp,
                        crc,
                        method,
                        solid: flags & 0x0010 != 0,
                        version,
                    });
                }
            }
            0x7B => break,
            _ => {
                if flags & 0x8000 != 0 {
                    add = le32(&read_at(f, pos + 7, 4)?, 0) as u64;
                }
            }
        }
        pos += hsize + add;
    }
    Ok(entries)
}

/// RAR 4 file name: with the Unicode flag, either plain UTF-8 or "ASCII name \0 packed
/// Unicode name" (the ASCII part is enough to sort pages and pick the decoder).
fn rar_name(raw: &[u8], unicode: bool) -> String {
    match raw.iter().position(|&b| b == 0) {
        Some(z) => cp850(&raw[..z]),
        None if unicode => String::from_utf8_lossy(raw).into_owned(),
        None => cp850(raw),
    }
}

fn rar_read(archive: &Path, idx: &Index, i: usize) -> io::Result<Arc<Vec<u8>>> {
    let e = &idx.entries[i];
    let mut f = File::open(archive)?;
    if e.method == 0x30 {
        let data = read_at(&mut f, e.offset, e.packed)?;
        check_crc(e, &data)?;
        return Ok(Arc::new(data));
    }
    if !matches!(e.version, 29 | 36) {
        return Err(bad(format!("RAR : version de compression {} non prise en charge", e.version)));
    }
    if !e.solid {
        let packed = read_at(&mut f, e.offset, e.packed)?;
        let data = Unpack29::new().unpack(&packed, e.size as usize, false).map_err(io::Error::other)?;
        check_crc(e, &data)?;
        return Ok(Arc::new(data));
    }

    // Solid stream: decode from the start of the chain (or from where the decoder stopped).
    let mut st = idx.solid.lock().unwrap();
    if let Some((_, d)) = st.kept.iter().find(|(k, _)| *k == i) {
        return Ok(d.clone());
    }
    let start = (0..=i).rev().find(|&j| idx.entries[j].method != 0x30 && !idx.entries[j].solid).unwrap_or(0);
    let resume = st.decoder.is_some() && st.next > start && st.next <= i;
    let from = if resume { st.next } else { start };
    let mut decoder = if resume { st.decoder.take().unwrap() } else { Box::new(Unpack29::new()) };
    let mut result = None;
    for (j, ej) in idx.entries.iter().enumerate().take(i + 1).skip(from) {
        let data = if ej.method == 0x30 {
            read_at(&mut f, ej.offset, ej.packed)?
        } else {
            let packed = read_at(&mut f, ej.offset, ej.packed)?;
            match decoder.unpack(&packed, ej.size as usize, j != start && ej.solid) {
                Ok(d) => d,
                Err(err) => {
                    st.decoder = None;
                    return Err(io::Error::other(err));
                }
            }
        };
        if let Err(err) = check_crc(ej, &data) {
            st.decoder = None;
            return Err(err);
        }
        let data = Arc::new(data);
        if j == i {
            result = Some(data.clone());
        }
        if !st.kept.iter().any(|(k, _)| *k == j) {
            st.kept.push((j, data));
        }
    }
    st.decoder = Some(decoder);
    st.next = i + 1;
    // Bound the pages kept (oldest first, never the one just decoded).
    let mut total: usize = st.kept.iter().map(|(_, d)| d.len()).sum();
    while total > SOLID_KEEP_BYTES && st.kept.len() > 1 {
        total -= st.kept.remove(0).1.len();
    }
    Ok(result.expect("page décodée"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_names() {
        assert_eq!(CP850_HIGH.chars().count(), 128);
        assert_eq!(cp850(b"Num\x82riser0001.jpg"), "Numériser0001.jpg");
    }

    #[test]
    fn virtual_paths() {
        let p = Path::new(r"C:\BD\Tome 1.cbr\pages\01.jpg");
        let (a, e) = split(p).unwrap();
        assert_eq!(a, Path::new(r"C:\BD\Tome 1.cbr"));
        assert_eq!(e, r"pages\01.jpg");
        assert!(split(Path::new(r"C:\Photos\img.jpg")).is_none());
        assert!(split(Path::new(r"C:\BD\Tome 1.cbr")).is_none());
    }

    #[test]
    fn zip_archive_with_stored_and_deflated_pages() {
        // Minimal ZIP written by hand: a stored and a deflated entry.
        fn push16(v: &mut Vec<u8>, x: u16) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        fn push32(v: &mut Vec<u8>, x: u32) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        let files: Vec<(&str, Vec<u8>, u16)> = vec![
            ("p10.jpg", b"dix".to_vec(), 0),
            ("p2.jpg", b"deux deux deux deux deux deux".to_vec(), 8),
            ("notes.txt", b"x".to_vec(), 0),
        ];
        let (mut zip, mut cd) = (Vec::new(), Vec::new());
        for (name, data, method) in &files {
            let packed = if *method == 8 { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.clone() };
            let offset = zip.len() as u32;
            let crc = crc32fast::hash(data);
            push32(&mut zip, 0x0403_4b50);
            for x in [20u16, 0, *method, 0, 0] {
                push16(&mut zip, x);
            }
            push32(&mut zip, crc);
            push32(&mut zip, packed.len() as u32);
            push32(&mut zip, data.len() as u32);
            push16(&mut zip, name.len() as u16);
            push16(&mut zip, 0);
            zip.extend_from_slice(name.as_bytes());
            zip.extend_from_slice(&packed);
            push32(&mut cd, 0x0201_4b50);
            for x in [20u16, 20, 0, *method, 0, 0] {
                push16(&mut cd, x);
            }
            push32(&mut cd, crc);
            push32(&mut cd, packed.len() as u32);
            push32(&mut cd, data.len() as u32);
            for x in [name.len() as u16, 0, 0, 0, 0] {
                push16(&mut cd, x);
            }
            push32(&mut cd, 0);
            push32(&mut cd, offset);
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = zip.len() as u32;
        zip.extend_from_slice(&cd);
        push32(&mut zip, 0x0605_4b50);
        for x in [0u16, 0, files.len() as u16, files.len() as u16] {
            push16(&mut zip, x);
        }
        push32(&mut zip, cd.len() as u32);
        push32(&mut zip, cd_offset);
        push16(&mut zip, 0);

        let dir = std::env::temp_dir().join(format!("yannsee_zip_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("BD.cbr"); // ZIP content with a .cbr extension: detected anyway
        std::fs::write(&archive, &zip).unwrap();
        let pages = list(&archive, |p| p.extension().is_some_and(|e| e == "jpg")).unwrap();
        assert_eq!(pages, vec![archive.join("p2.jpg"), archive.join("p10.jpg")]);
        assert_eq!(read(&pages[0]).unwrap(), files[1].1);
        assert_eq!(read(&pages[1]).unwrap(), b"dix");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Manual check on real comic archives: decodes every page of every `.cbr` / `.cbz` in
    /// `YANNSEE_ARCHIVES` (CRC-checked). Read only.
    /// `YANNSEE_ARCHIVES=<folder> cargo test --release archive_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn archive_probe() {
        let dir = std::env::var("YANNSEE_ARCHIVES").expect("YANNSEE_ARCHIVES");
        let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| is_archive(p))
            .collect();
        names.sort();
        for a in names {
            let t0 = std::time::Instant::now();
            let pages = match list(&a, |_| true) {
                Ok(p) => p,
                Err(e) => {
                    println!("{} : {e}", a.display());
                    continue;
                }
            };
            let t_list = t0.elapsed();
            let (mut ok, mut bytes, mut first_err) = (0, 0usize, None);
            for p in &pages {
                match read(p) {
                    Ok(d) => {
                        ok += 1;
                        bytes += d.len();
                    }
                    Err(e) => {
                        first_err.get_or_insert(format!("{} : {e}", p.display()));
                    }
                }
            }
            println!(
                "{} : {ok}/{} pages, {:.1} Mo en {:?} (liste {t_list:?}){}",
                a.file_name().unwrap().to_string_lossy(),
                pages.len(),
                bytes as f64 / 1e6,
                t0.elapsed(),
                first_err.map(|e| format!("\n   1re erreur : {e}")).unwrap_or_default()
            );
        }
    }
}
