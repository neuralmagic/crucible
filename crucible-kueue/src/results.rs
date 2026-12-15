//! How a Job's result files travel: the collector opens an upload with a [`Manifest`] naming every
//! file it found, sends a gzipped tar of exactly those files ([`Directory::archive`]) in numbered
//! parts, each with its digest, and finishes it with the whole archive's digest. The server keeps
//! the archive once [`verify`] has matched it to the manifest.

pub mod store;
pub mod upload;

use flate2::Compression;
use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

/// The deepest directory the collector descends into; anything deeper is listed as unread.
const MAX_DEPTH: usize = 64;

/// The longest manifest the server reads.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

/// The size of every part of an upload but its last.
pub const PART_BYTES: u64 = 8 * 1024 * 1024;

/// The header carrying the hex SHA-256 of an uploaded part or a downloaded archive.
pub const SHA256_HEADER: &str = "x-crucible-sha256";

/// What the server answers a collector that opens an upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Begun {
    /// The pod's files are already collected; no later upload replaces them.
    Collected(Receipt),
    /// Send the archive's parts below `location`, the upload's path, then finish it there.
    Open {
        upload: String,
        part_bytes: u64,
        location: String,
    },
}

/// The call that finishes an upload: how many parts the archive was sent in, and its digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finish {
    pub parts: u32,
    pub sha256: String,
}

/// What the server keeps of a pod's files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub files: usize,
    pub bytes: u64,
    pub sha256: String,
    pub archive_bytes: u64,
}

/// What a tar adds around each file, at most: its header, its padding, and a long name's blocks.
const TAR_OVERHEAD: u64 = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unread {
    pub path: String,
    pub error: String,
}

/// Every file of a results directory: the ones the archive holds, in its order, and the ones it
/// leaves out with the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: Vec<Entry>,
    pub unread: Vec<Unread>,
}

impl Manifest {
    pub fn bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|f| f.bytes)
            .fold(0, u64::saturating_add)
    }

    /// The most bytes the gzipped tar of these files takes.
    pub fn archive_cap(&self) -> u64 {
        let files = u64::try_from(self.files.len()).unwrap_or(u64::MAX);
        let tar = self
            .bytes()
            .saturating_add(files.saturating_add(2).saturating_mul(TAR_OVERHEAD));
        tar.saturating_add(tar / 64).saturating_add(1 << 20)
    }
}

/// Whether `path` names a file below the directory it is relative to.
pub fn confined(path: &str) -> bool {
    let mut components = Path::new(path).components().peekable();
    components.peek().is_some() && components.all(|c| matches!(c, Component::Normal(_)))
}

/// A walked results directory: its manifest and where each listed file is.
#[derive(Debug)]
pub struct Directory {
    pub manifest: Manifest,
    full: Vec<PathBuf>,
}

impl Directory {
    pub fn walk(dir: &Path) -> Self {
        let mut walked = Self {
            manifest: Manifest::default(),
            full: Vec::new(),
        };
        walked.visit(dir, "", 0);
        walked
    }

    fn unread(&mut self, path: String, error: impl ToString) {
        self.manifest.unread.push(Unread {
            path,
            error: error.to_string(),
        });
    }

    fn visit(&mut self, dir: &Path, prefix: &str, depth: usize) {
        let shown = || match prefix {
            "" => ".".to_string(),
            p => p.to_string(),
        };
        if depth >= MAX_DEPTH {
            return self.unread(shown(), format!("deeper than {MAX_DEPTH} directories"));
        }
        let mut entries = Vec::new();
        match fs::read_dir(dir) {
            Err(e) => return self.unread(shown(), e),
            Ok(read) => {
                for entry in read {
                    match entry {
                        Ok(entry) => entries.push(entry),
                        Err(e) => return self.unread(shown(), e),
                    }
                }
            }
        }
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            let path = match prefix {
                "" => name.to_string_lossy().into_owned(),
                p => format!("{p}/{}", name.to_string_lossy()),
            };
            if name.to_str().is_none() {
                self.unread(path, "its name is not UTF-8");
                continue;
            }
            let full = entry.path();
            match fs::symlink_metadata(&full) {
                Err(e) => self.unread(path, e),
                Ok(meta) if meta.is_dir() => self.visit(&full, &path, depth + 1),
                Ok(meta) if meta.is_file() => match File::open(&full) {
                    Ok(_) => {
                        self.manifest.files.push(Entry {
                            path,
                            bytes: meta.len(),
                        });
                        self.full.push(full);
                    }
                    Err(e) => self.unread(path, e),
                },
                Ok(_) => self.unread(path, "not a regular file"),
            }
        }
    }

    /// Writes the gzipped tar of the listed files to `out`. A file whose size changed since the
    /// walk is an error, not a short or padded entry.
    pub fn archive(&self, out: impl Write) -> io::Result<()> {
        let mut tar = tar::Builder::new(GzEncoder::new(out, Compression::fast()));
        for (entry, full) in self.manifest.files.iter().zip(&self.full) {
            let changed = || {
                io::Error::other(format!(
                    "{} changed size while it was archived; it was {} bytes",
                    entry.path, entry.bytes
                ))
            };
            let mut header = tar::Header::new_gnu();
            header.set_size(entry.bytes);
            header.set_mode(0o644);
            header.set_mtime(0);
            let mut file = Counted::new(File::open(full)?.take(entry.bytes));
            tar.append_data(&mut header, &entry.path, &mut file)?;
            if file.count != entry.bytes || fs::metadata(full)?.len() != entry.bytes {
                return Err(changed());
            }
        }
        tar.into_inner()?.finish()?.flush()
    }
}

struct Counted<R> {
    inner: R,
    count: u64,
}

impl<R> Counted<R> {
    fn new(inner: R) -> Self {
        Self { inner, count: 0 }
    }
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += u64::try_from(n).unwrap_or(u64::MAX);
        Ok(n)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Damaged {
    #[error("the archive does not unpack: {0}")]
    Unpack(String),
    #[error("the archive names {0:?}, which is no file below the results directory")]
    Path(String),
    #[error("the archive's entry {index} is {got:?}, where the manifest names {want:?}")]
    Mismatch {
        index: usize,
        got: Entry,
        want: Option<Entry>,
    },
    #[error("the archive holds {got} files, where the manifest names {want}")]
    Missing { got: usize, want: usize },
    #[error("bytes follow the archive's end")]
    Trailing,
}

fn unpack(e: io::Error) -> Damaged {
    Damaged::Unpack(e.to_string())
}

fn entry_path(entry: &tar::Entry<impl Read>) -> Result<String, Damaged> {
    let path = entry.path().map_err(unpack)?;
    let path = path.to_str().unwrap_or_default().to_string();
    match entry.header().entry_type().is_file() && confined(&path) {
        true => Ok(path),
        false => Err(Damaged::Path(path)),
    }
}

/// Checks that `archive` is a whole gzipped tar of exactly the files `manifest` names, in its
/// order and at its sizes, and nothing after it.
pub fn verify(archive: impl Read, manifest: &Manifest) -> Result<(), Damaged> {
    let mut tar = tar::Archive::new(GzDecoder::new(io::BufReader::with_capacity(
        1 << 16,
        archive,
    )));
    let mut index = 0;
    for entry in tar.entries().map_err(unpack)? {
        let mut entry = entry.map_err(unpack)?;
        let got = Entry {
            path: entry_path(&entry)?,
            bytes: entry.header().size().map_err(unpack)?,
        };
        let want = manifest.files.get(index);
        if want != Some(&got) {
            return Err(Damaged::Mismatch {
                index,
                got,
                want: want.cloned(),
            });
        }
        let read = io::copy(&mut (&mut entry).take(got.bytes), &mut io::sink()).map_err(unpack)?;
        if read != got.bytes {
            return Err(Damaged::Unpack(format!("{} ends early", got.path)));
        }
        index += 1;
    }
    if index != manifest.files.len() {
        return Err(Damaged::Missing {
            got: index,
            want: manifest.files.len(),
        });
    }
    let mut gz = tar.into_inner();
    io::copy(&mut gz, &mut io::sink()).map_err(unpack)?;
    let mut rest = gz.into_inner();
    match rest.fill_buf().map_err(unpack)?.is_empty() {
        true => Ok(()),
        false => Err(Damaged::Trailing),
    }
}

/// What [`select`] took from an archive.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selected {
    /// The wanted files that fit the budget, with their contents.
    pub contents: Vec<(String, Vec<u8>)>,
    /// The wanted files past the budget.
    pub omitted: Vec<Entry>,
}

/// The contents of the `wanted` files (every file when `None`) of a stored archive, within
/// `budget` bytes.
pub fn select(
    archive: impl Read,
    wanted: Option<&[String]>,
    budget: u64,
) -> Result<Selected, Damaged> {
    let mut tar = tar::Archive::new(GzDecoder::new(io::BufReader::with_capacity(
        1 << 16,
        archive,
    )));
    let mut left = budget;
    let mut selected = Selected::default();
    for entry in tar.entries().map_err(unpack)? {
        let entry = entry.map_err(unpack)?;
        let path = entry_path(&entry)?;
        let bytes = entry.header().size().map_err(unpack)?;
        if wanted.is_some_and(|w| !w.contains(&path)) {
            continue;
        }
        if bytes > left {
            selected.omitted.push(Entry { path, bytes });
            continue;
        }
        let mut data = Vec::new();
        entry.take(bytes).read_to_end(&mut data).map_err(unpack)?;
        left -= bytes;
        selected.contents.push((path, data));
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use crate::results::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    fn archived(dir: &Path) -> (Manifest, Vec<u8>) {
        let walked = Directory::walk(dir);
        let mut out = Vec::new();
        walked.archive(&mut out).unwrap();
        (walked.manifest, out)
    }

    #[test]
    fn a_directory_round_trips_through_the_archive_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let binary = noise(200_000);
        fs::create_dir_all(dir.path().join("runs/a b")).unwrap();
        fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
        fs::write(dir.path().join("runs/a b/trace.bin"), &binary).unwrap();
        fs::write(dir.path().join("runs/empty"), b"").unwrap();
        let long = format!("{}/deep.txt", "d".repeat(120));
        fs::create_dir_all(dir.path().join("d".repeat(120))).unwrap();
        fs::write(dir.path().join(&long), b"deep").unwrap();

        let (manifest, archive) = archived(dir.path());
        assert_eq!(
            manifest.files,
            [
                (long.as_str(), 4),
                ("result.json", 12),
                ("runs/a b/trace.bin", 200_000),
                ("runs/empty", 0),
            ]
            .map(|(path, bytes)| Entry {
                path: path.to_string(),
                bytes
            })
        );
        assert!(manifest.unread.is_empty());
        assert_eq!(manifest.bytes(), 200_016);
        assert!(u64::try_from(archive.len()).unwrap() <= manifest.archive_cap());
        verify(archive.as_slice(), &manifest).unwrap();
        let all = select(archive.as_slice(), None, u64::MAX).unwrap();
        assert_eq!(
            all.contents,
            [
                (long, b"deep".to_vec()),
                ("result.json".to_string(), br#"{"p50": 1.5}"#.to_vec()),
                ("runs/a b/trace.bin".to_string(), binary),
                ("runs/empty".to_string(), Vec::new()),
            ]
        );
    }

    #[test]
    fn more_than_four_thousand_files_are_all_archived() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5000 {
            fs::write(dir.path().join(format!("f{i:05}")), b"x").unwrap();
        }
        let (manifest, archive) = archived(dir.path());
        assert_eq!(manifest.files.len(), 5000);
        verify(archive.as_slice(), &manifest).unwrap();
    }

    #[test]
    fn select_returns_the_wanted_files_within_the_budget_and_names_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.json"), br#"{"p50":1}"#).unwrap();
        fs::write(dir.path().join("b.bin"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(dir.path().join("c.txt"), b"hello").unwrap();
        let (_, archive) = archived(dir.path());
        let some = select(archive.as_slice(), None, 13).unwrap();
        assert_eq!(
            some.contents
                .iter()
                .map(|c| c.0.as_str())
                .collect::<Vec<_>>(),
            ["a.json", "b.bin"]
        );
        assert_eq!(
            some.omitted,
            [Entry {
                path: "c.txt".into(),
                bytes: 5
            }]
        );
        let wanted = ["c.txt".to_string()];
        let one = select(archive.as_slice(), Some(&wanted), 1024).unwrap();
        assert_eq!(one.contents, [("c.txt".to_string(), b"hello".to_vec())]);
        assert!(one.omitted.is_empty());
    }

    #[test]
    fn what_is_not_a_readable_regular_file_is_named_and_left_out() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("kept"), b"k").unwrap();
        fs::write(dir.path().join("secret"), b"s").unwrap();
        fs::set_permissions(dir.path().join("secret"), fs::Permissions::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.path().join("link")).unwrap();
        fs::create_dir(dir.path().join("closed")).unwrap();
        fs::set_permissions(dir.path().join("closed"), fs::Permissions::from_mode(0o000)).unwrap();

        let walked = Directory::walk(dir.path());
        fs::set_permissions(dir.path().join("closed"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            walked.manifest.files,
            [Entry {
                path: "kept".into(),
                bytes: 1
            }]
        );
        let unread: Vec<(&str, &str)> = walked
            .manifest
            .unread
            .iter()
            .map(|u| (u.path.as_str(), u.error.as_str()))
            .collect();
        assert_eq!(unread.len(), 3, "{unread:?}");
        assert_eq!(unread[0].0, "closed");
        assert_eq!(unread[1], ("link", "not a regular file"));
        assert_eq!(unread[2].0, "secret");
        assert!(unread[2].1.contains("ermission denied"), "{unread:?}");
    }

    #[test]
    fn a_missing_directory_is_one_unread_entry_and_an_empty_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (manifest, archive) = archived(&dir.path().join("absent"));
        assert_eq!(manifest.unread.len(), 1);
        assert_eq!(manifest.unread[0].path, ".");
        verify(archive.as_slice(), &manifest).unwrap();
    }

    #[test]
    fn a_directory_past_the_depth_limit_is_listed_as_unread() {
        let dir = tempfile::tempdir().unwrap();
        let deep: PathBuf = (0..=MAX_DEPTH).map(|i| format!("d{i}")).collect();
        fs::create_dir_all(dir.path().join(&deep)).unwrap();
        fs::write(dir.path().join(&deep).join("f"), b"x").unwrap();
        let walked = Directory::walk(dir.path());
        assert!(walked.manifest.files.is_empty());
        assert_eq!(walked.manifest.unread.len(), 1);
        assert_eq!(
            walked.manifest.unread[0].error,
            "deeper than 64 directories"
        );
    }

    #[test]
    fn a_file_that_grows_while_it_is_archived_fails_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("log"), b"one").unwrap();
        let walked = Directory::walk(dir.path());
        fs::write(dir.path().join("log"), b"one two").unwrap();
        let error = walked.archive(Vec::new()).unwrap_err();
        assert!(error.to_string().contains("log changed size"), "{error}");
    }

    #[test]
    fn an_archive_that_was_cut_altered_or_padded_does_not_verify() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), noise(10_000)).unwrap();
        fs::write(dir.path().join("b"), b"bee").unwrap();
        let (manifest, archive) = archived(dir.path());

        let cut = &archive[..archive.len() - 4];
        assert!(matches!(verify(cut, &manifest), Err(Damaged::Unpack(_))));

        let mut flipped = archive.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x55;
        assert!(verify(flipped.as_slice(), &manifest).is_err());

        let mut padded = archive.clone();
        padded.extend_from_slice(b"junk");
        assert_eq!(verify(padded.as_slice(), &manifest), Err(Damaged::Trailing));

        let mut fewer = manifest.clone();
        fewer.files.pop();
        assert!(matches!(
            verify(archive.as_slice(), &fewer),
            Err(Damaged::Mismatch {
                index: 1,
                want: None,
                ..
            })
        ));
        let mut more = manifest.clone();
        more.files.push(Entry {
            path: "c".into(),
            bytes: 1,
        });
        assert_eq!(
            verify(archive.as_slice(), &more),
            Err(Damaged::Missing { got: 2, want: 3 })
        );
        let mut resized = manifest.clone();
        resized.files[1].bytes = 4;
        assert!(matches!(
            verify(archive.as_slice(), &resized),
            Err(Damaged::Mismatch { index: 1, .. })
        ));
    }

    fn forged(entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (path, kind) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(1);
            header.set_mode(0o644);
            let name = header.as_old_mut().name.as_mut_slice();
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            tar.append(&header, &b"x"[..]).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn an_archive_naming_a_path_outside_the_directory_is_refused() {
        for (path, kind) in [
            ("../escape", tar::EntryType::Regular),
            ("/etc/passwd", tar::EntryType::Regular),
            ("a/../../b", tar::EntryType::Regular),
            ("link", tar::EntryType::Symlink),
        ] {
            let archive = forged(&[(path, kind)]);
            let manifest = Manifest {
                files: vec![Entry {
                    path: path.into(),
                    bytes: 1,
                }],
                unread: Vec::new(),
            };
            assert_eq!(
                verify(archive.as_slice(), &manifest),
                Err(Damaged::Path(path.to_string())),
                "{path}"
            );
            assert_eq!(
                select(archive.as_slice(), None, 1024),
                Err(Damaged::Path(path.to_string())),
                "{path}"
            );
        }
    }

    #[test]
    fn only_paths_below_the_directory_are_confined() {
        for good in ["a", "a/b.json", "a b/c"] {
            assert!(confined(good), "{good}");
        }
        for bad in ["", "/a", "..", "a/../b", "./a", "a/.."] {
            assert!(!confined(bad), "{bad}");
        }
    }
}
