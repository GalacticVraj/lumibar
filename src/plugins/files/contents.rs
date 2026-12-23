//! What's inside: the main kind of file in each folder (the folder's icon wears that kind's
//! colour, photo folders show a peek of two photos).

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::fsx;

/// The group a file's extension belongs to: the same groups, and colours, as the page's.
pub(super) fn kind_of(ext: &str) -> Option<&'static str> {
    const K: [(&str, &str); 7] = [
        ("image", "jpg jpeg png gif webp bmp heic heif svg tif tiff avif ico raw cr2 nef"),
        ("video", "mp4 mkv mov webm avi wmv m4v flv 3gp"),
        ("audio", "mp3 wav flac m4a ogg aac wma opus"),
        ("doc", "pdf doc docx txt md rtf odt xls xlsx csv ppt pptx odp ods epub log one"),
        ("code", "rs js ts tsx jsx py json html css c cpp h hpp cs java go kt swift ps1 sh toml yaml yml xml ini sql lua rb php"),
        ("archive", "zip rar 7z tar gz bz2 xz iso cab"),
        ("app", "exe msi lnk appx msix msixbundle bat cmd url appref-ms"),
    ];
    let e = ext.to_ascii_lowercase();
    K.iter().find(|(_, l)| l.split(' ').any(|x| x == e)).map(|(k, _)| *k)
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default()
}

/// For each folder in `dir`: `{k, n, pics}`, the kind most of its files are (looking at its first
/// 200 entries), how many files that was, and for photo folders up to two photos. Folders
/// without a clear main kind are left out. Gives up after 1.5 s; the rest stay plain.
pub(super) fn tints(dir: &Path) -> Value {
    let t0 = Instant::now();
    let mut out = serde_json::Map::new();
    let Ok(items) = fsx::list(dir, false) else { return Value::Object(out) };
    for f in items.iter().filter(|e| e.dir && !e.reparse && !e.online_only).take(3000) {
        if t0.elapsed() > Duration::from_millis(1500) {
            break;
        }
        if let Some(t) = tint(Path::new(&f.path)) {
            out.insert(f.path.clone(), t);
        }
    }
    Value::Object(out)
}

fn tint(dir: &Path) -> Option<Value> {
    const PICS: [&str; 6] = ["jpg", "jpeg", "png", "gif", "webp", "bmp"];
    let rd = std::fs::read_dir(fsx::verbatim(dir)).ok()?;
    let (mut n, mut files, mut pics) = (HashMap::<&str, usize>::new(), 0usize, Vec::new());
    for de in rd.flatten().take(200) {
        if !de.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = de.file_name().to_string_lossy().into_owned();
        let low = name.to_ascii_lowercase();
        if low.starts_with('.') || low == "desktop.ini" || low == "thumbs.db" {
            continue;
        }
        files += 1;
        let ext = ext_of(&name);
        if let Some(k) = kind_of(&ext) {
            *n.entry(k).or_default() += 1;
        }
        if pics.len() < 2 && PICS.contains(&ext.as_str()) {
            pics.push(dir.join(&name).to_string_lossy().into_owned());
        }
    }
    let (k, c) = n.into_iter().max_by_key(|&(k, c)| (c, k))?;
    (c >= 2 && c * 2 > files).then(|| json!({"k": k, "n": files, "pics": if k == "image" { pics } else { Vec::new() }}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-contents-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn put(p: &Path, bytes: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn kinds_match_the_page() {
        assert_eq!(kind_of("JPG"), Some("image"));
        assert_eq!(kind_of("rs"), Some("code"));
        assert_eq!(kind_of("weird"), None);
    }

    #[test]
    fn a_folder_wears_the_kind_most_of_its_files_are() {
        let d = tmp("tints");
        for n in ["a.jpg", "b.png", "c.jpg", "notes.txt"] {
            put(&d.join("Trip").join(n), 10);
        }
        put(&d.join("Trip").join("desktop.ini"), 10);
        for n in ["a.mp3", "b.mp3"] {
            put(&d.join("Songs").join(n), 10);
        }
        for n in ["a.pdf", "b.mp3", "c.zip", "d.exe"] {
            put(&d.join("Mixed").join(n), 10);
        }
        std::fs::create_dir_all(d.join("Empty")).unwrap();
        let t = tints(&d);
        let trip = &t[d.join("Trip").to_string_lossy().as_ref()];
        assert_eq!(trip["k"], "image");
        assert_eq!(trip["n"], 4, "desktop.ini isn't counted");
        assert_eq!(trip["pics"].as_array().unwrap().len(), 2);
        assert_eq!(t[d.join("Songs").to_string_lossy().as_ref()]["k"], "audio");
        assert!(t.get(d.join("Mixed").to_string_lossy().as_ref()).is_none(), "no main kind, no tint");
        assert!(t.get(d.join("Empty").to_string_lossy().as_ref()).is_none());
    }
}
