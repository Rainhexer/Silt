//! What a scanned folder is made of: bytes per kind of file, and the largest
//! single files. Computed from the in-memory tree, so it never touches the
//! disk and also works on a tree that is still being filled.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::DirNode;

/// Broad family a file belongs to. The order is fixed: each kind keeps its
/// chart color no matter how it ranks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Video,
    Archive,
    Audio,
    DiskImage,
    Image,
    Text,
    Data,
    Program,
    Other,
}

impl FileKind {
    pub const ALL: [FileKind; 9] = [
        FileKind::Video,
        FileKind::Archive,
        FileKind::Audio,
        FileKind::DiskImage,
        FileKind::Image,
        FileKind::Text,
        FileKind::Data,
        FileKind::Program,
        FileKind::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FileKind::Video => "Video",
            FileKind::Archive => "Archives",
            FileKind::Audio => "Audio",
            FileKind::DiskImage => "Disk images",
            FileKind::Image => "Pictures",
            FileKind::Text => "Docs & code",
            FileKind::Data => "App data",
            FileKind::Program => "Programs",
            FileKind::Other => "Other",
        }
    }

    /// Classify a lowercase extension (no dot).
    fn from_ext(ext: &str) -> FileKind {
        match ext {
            "mkv" | "mp4" | "avi" | "mov" | "webm" | "m4v" | "wmv" | "flv" | "mpg" | "mpeg"
            | "m2ts" | "vob" | "ogv" | "3gp" | "bk2" | "bik" | "usm" | "m4s" => FileKind::Video,
            "zip" | "tar" | "gz" | "tgz" | "xz" | "zst" | "bz2" | "7z" | "rar" | "lz4" | "lzma"
            | "br" | "deb" | "rpm" | "apk" | "jar" | "war" | "whl" | "crate" | "cab" | "pkg"
            | "xpi" | "nar" | "gem" | "pack" | "nupkg" => FileKind::Archive,
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "aiff" | "aif" | "wma"
            | "mid" | "wem" | "bnk" | "fsb" | "sf2" => FileKind::Audio,
            "iso" | "img" | "qcow2" | "qcow" | "vdi" | "vmdk" | "vhd" | "vhdx" | "raw" | "dmg"
            | "squashfs" | "sfs" | "snap" | "wim" | "appimage" | "swap" | "sparseimage"
            | "erofs" => FileKind::DiskImage,
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "svg" | "ico"
            | "heic" | "heif" | "avif" | "jxl" | "psd" | "xcf" | "kra" | "cr2" | "cr3" | "nef"
            | "arw" | "dng" | "exr" | "hdr" | "tga" | "dds" | "ktx2" | "blend" | "blend1" | "icns" => {
                FileKind::Image
            }
            "txt" | "md" | "rst" | "pdf" | "doc" | "docx" | "odt" | "xls" | "xlsx" | "ods"
            | "ppt" | "pptx" | "odp" | "epub" | "mobi" | "tex" | "html" | "htm" | "css"
            | "scss" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "json" | "jsonl" | "xml"
            | "yaml" | "yml" | "toml" | "ini" | "conf" | "csv" | "tsv" | "log" | "c" | "h"
            | "cc" | "cpp" | "hpp" | "cs" | "rs" | "go" | "py" | "pyi" | "rb" | "php" | "java"
            | "kt" | "swift" | "lua" | "sh" | "zsh" | "fish" | "pl" | "sql" | "map" | "po"
            | "vue" | "svelte" | "zig" | "nix" => FileKind::Text,
            "db" | "sqlite" | "sqlite3" | "db3" | "mdb" | "ldb" | "sst" | "wal" | "ibd"
            | "journal" | "dat" | "data" | "bin" | "pak" | "vpk" | "wad" | "ucas" | "utoc"
            | "bsa" | "ba2" | "assets" | "ress" | "bundle" | "rpf" | "forge" | "arc" | "cas"
            | "gguf" | "ggml" | "safetensors" | "ckpt" | "pt" | "pth" | "onnx" | "npy" | "npz"
            | "h5" | "parquet" | "arrow" | "pickle" | "pkl" | "cache" | "idx" | "mca"
            | "asar" | "archive" | "ttpf" | "vfs0" | "bsp" | "sav" | "glb" => FileKind::Data,
            "so" | "dll" | "exe" | "dylib" | "a" | "o" | "lib" | "ko" | "elf" | "rlib"
            | "rmeta" | "pyc" | "pyo" | "class" | "node" | "wasm" | "msi" | "efi" | "pdb"
            | "debug" | "sys" | "ttf" | "otf" | "ttc" | "woff" | "woff2" | "mo"
            | "gch" | "jmod" | "bc" => FileKind::Program,
            _ => FileKind::Other,
        }
    }
}

/// Longest extension considered; anything longer is a name with a dot in it.
const EXT_MAX: usize = 12;
type ExtKey = [u8; EXT_MAX];

/// Lowercased extension of a file name, zero-padded; all zero when the name
/// has none worth reporting (`README`, `.bashrc`, `backup.20261201`).
fn ext_key(name: &[u8]) -> ExtKey {
    let mut key = [0u8; EXT_MAX];
    // Versioned libraries: libfoo.so.1.2.3
    if name.windows(4).any(|w| w == b".so.") {
        key[..2].copy_from_slice(b"so");
        return key;
    }
    if name == b"swapfile" {
        key[..4].copy_from_slice(b"swap");
        return key;
    }
    let Some(dot) = name.iter().rposition(|b| *b == b'.') else { return key };
    let ext = &name[dot + 1..];
    if dot == 0
        || ext.is_empty()
        || ext.len() > EXT_MAX
        || !ext.iter().all(u8::is_ascii_alphanumeric)
        || ext.iter().all(u8::is_ascii_digit)
    {
        return key;
    }
    for (k, b) in key.iter_mut().zip(ext) {
        *k = b.to_ascii_lowercase();
    }
    key
}

fn key_str(key: &ExtKey) -> &str {
    let len = key.iter().position(|b| *b == 0).unwrap_or(EXT_MAX);
    std::str::from_utf8(&key[..len]).unwrap_or("")
}

/// Best guess for files whose name says nothing about them (no extension, or
/// an unknown one), from the folder they sit in.
fn kind_from_dir(dir: &Path) -> FileKind {
    if matches!(dir.file_name().map(OsStr::as_bytes), Some(b"bin" | b"sbin" | b"libexec")) {
        return FileKind::Program;
    }
    let mut parent: &[u8] = b"";
    for part in dir.iter().map(OsStr::as_bytes) {
        match (parent, part) {
            // Cargo / Maven build output.
            (b"target", b"debug" | b"release" | b"classes") => return FileKind::Program,
            // Game libraries, Wine prefixes, per-user app storage and caches.
            (_, b"steamapps" | b"drive_c" | b".cache" | b".config" | b".npm" | b".ollama")
            | (b".local", b"share" | b"state")
            | (b".var", b"app")
            | (b"var", b"lib" | b"cache")
            | (b"Library", b"Caches" | b"Application Support" | b"Containers") => {
                return FileKind::Data
            }
            _ => {}
        }
        parent = part;
    }
    FileKind::Other
}

#[derive(Debug, Clone)]
pub struct KindStat {
    pub kind: FileKind,
    pub bytes: u64,
    /// The extension holding the most bytes within this kind; empty when
    /// those files have none.
    pub top_ext: String,
}

#[derive(Debug, Clone)]
pub struct BigFile {
    pub path: PathBuf,
    pub size: u64,
    pub kind: FileKind,
}

#[derive(Debug, Clone, Default)]
pub struct TreeStats {
    /// Kinds that hold any bytes, largest first.
    pub kinds: Vec<KindStat>,
    /// The largest files, largest first (at most [`TOP_FILES`]).
    pub top_files: Vec<BigFile>,
    pub total_bytes: u64,
}

/// How many of the largest files are kept.
pub const TOP_FILES: usize = 24;

/// Tally everything below `root` that the scan has found so far.
pub fn collect(root: &Arc<DirNode>) -> TreeStats {
    // (kind, extension) → bytes. Kind is part of the key because
    // unrecognized files are split by the folder they sit in.
    let mut by_ext: HashMap<(FileKind, ExtKey), u64> = HashMap::new();
    let mut kind_of: HashMap<ExtKey, FileKind> = HashMap::new();
    let mut top: BinaryHeap<Reverse<(u64, PathBuf, usize)>> = BinaryHeap::new();
    let mut total = 0u64;

    let mut stack = vec![Arc::clone(root)];
    while let Some(node) = stack.pop() {
        let mut dir_kind: Option<FileKind> = None;
        let children = node.children();
        for (name, size) in children.files() {
            if size == 0 {
                continue;
            }
            total += size;
            let ext = ext_key(name.as_bytes());
            let mut kind = *kind_of.entry(ext).or_insert_with(|| FileKind::from_ext(key_str(&ext)));
            if kind == FileKind::Other {
                kind = *dir_kind.get_or_insert_with(|| kind_from_dir(node.path()));
            }
            *by_ext.entry((kind, ext)).or_default() += size;

            let full = top.len() >= TOP_FILES;
            if !full || top.peek().is_some_and(|Reverse((least, _, _))| size > *least) {
                if full {
                    top.pop();
                }
                top.push(Reverse((size, node.path().join(name), kind as usize)));
            }
        }
        stack.extend(children.dirs.iter().cloned());
    }

    let mut kinds: Vec<KindStat> = FileKind::ALL
        .iter()
        .filter_map(|&kind| {
            let mine = || by_ext.iter().filter(move |((k, _), _)| *k == kind);
            let bytes: u64 = mine().map(|(_, b)| b).sum();
            let ((_, ext), _) = mine().max_by_key(|((_, ext), b)| (**b, Reverse(*ext)))?;
            Some(KindStat { kind, bytes, top_ext: key_str(ext).to_string() })
        })
        .collect();
    kinds.sort_by_key(|k| Reverse(k.bytes));

    let mut top_files: Vec<BigFile> = top
        .into_iter()
        .map(|Reverse((size, path, kind))| BigFile { path, size, kind: FileKind::ALL[kind] })
        .collect();
    top_files.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));

    TreeStats { kinds, top_files, total_bytes: total }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{start_scan, ScanEvent, ScanOptions};
    use std::fs;

    fn ext(name: &str) -> String {
        key_str(&ext_key(name.as_bytes())).to_string()
    }

    #[test]
    fn extensions_are_normalized() {
        assert_eq!(ext("Movie.MKV"), "mkv");
        assert_eq!(ext("libc.so.6"), "so");
        assert_eq!(ext("a.tar.gz"), "gz");
        assert_eq!(ext("swapfile"), "swap");
        assert_eq!(ext("README"), "");
        assert_eq!(ext(".bashrc"), "");
        assert_eq!(ext("backup.20261201"), "");
        assert_eq!(ext("trailing."), "");
        assert_eq!(ext("weird.this-is-no-ext"), "");
    }

    #[test]
    fn unknown_files_are_classified_by_location() {
        let kind = |p: &str| kind_from_dir(Path::new(p));
        assert_eq!(kind("/usr/bin"), FileKind::Program);
        assert_eq!(kind("/home/a/proj/target/debug/build"), FileKind::Program);
        assert_eq!(kind("/home/a/.local/share/Steam/steamapps/common/G"), FileKind::Data);
        assert_eq!(kind("/home/a/.cache/x"), FileKind::Data);
        assert_eq!(kind("/home/a/Documents"), FileKind::Other);
        assert_eq!(kind("/home/a/share/target"), FileKind::Other);
    }

    #[test]
    fn kind_order_matches_discriminants() {
        for (i, k) in FileKind::ALL.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
    }

    #[test]
    fn tallies_kinds_and_ranks_files() {
        let root = std::env::temp_dir().join(format!("silt-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("deep/bin")).unwrap();
        let write = |p: &str, n: usize| fs::write(root.join(p), vec![0u8; n]).unwrap();
        write("a.mkv", 500);
        write("deep/b.MP4", 700);
        write("deep/c.zip", 300);
        write("deep/bin/tool", 200);
        write("notes", 50);
        write("empty.iso", 0);
        for i in 0..TOP_FILES {
            write(&format!("deep/f{i}.txt"), 1);
        }

        let h = start_scan(root.clone(), ScanOptions::default());
        while !matches!(h.receiver.recv().unwrap(), ScanEvent::Done) {}
        let s = collect(&h.node);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(s.total_bytes, h.node.size());
        let kinds: Vec<_> = s.kinds.iter().map(|k| (k.kind, k.bytes, k.top_ext.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (FileKind::Video, 1200, "mp4"),
                (FileKind::Archive, 300, "zip"),
                (FileKind::Program, 200, ""),
                (FileKind::Other, 50, ""),
                (FileKind::Text, TOP_FILES as u64, "txt"),
            ]
        );
        assert_eq!(s.top_files.len(), TOP_FILES);
        assert_eq!(s.top_files[0].path, root.join("deep/b.MP4"));
        assert_eq!(s.top_files[1].size, 500);
        assert!(s.top_files.windows(2).all(|w| w[0].size >= w[1].size));
    }
}
