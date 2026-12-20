//! Component-by-component path resolution confined beneath a root directory without traversing
//! symlinks or parent references.

use std::path::{Component, Path, PathBuf};

/// Why a relative path could not be resolved safely inside a root directory.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfineError {
    #[error("path {} is not root-relative", .path.display())]
    NotRelative { path: PathBuf },
    #[error("path {} traverses a symlink", .path.display())]
    Symlink { path: PathBuf },
    #[error("path {} has {links} hard links", .path.display())]
    HardLink { path: PathBuf, links: u64 },
    #[error("path {} is not a directory", .path.display())]
    NotADir { path: PathBuf },
    #[error("path {} is not a regular file", .path.display())]
    NotAFile { path: PathBuf },
}

pub fn resolve(root: &Path, rel: &Path) -> Result<PathBuf, ConfineError> {
    let mut path = root.to_path_buf();
    let mut seen = false;
    for component in rel.components() {
        let Component::Normal(part) = component else {
            return Err(ConfineError::NotRelative {
                path: rel.to_path_buf(),
            });
        };
        seen = true;
        path.push(part);
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            if metadata.file_type().is_symlink() {
                return Err(ConfineError::Symlink {
                    path: rel.to_path_buf(),
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.is_file() && metadata.nlink() > 1 {
                    return Err(ConfineError::HardLink {
                        path: rel.to_path_buf(),
                        links: metadata.nlink(),
                    });
                }
            }
        }
    }
    if !seen {
        return Err(ConfineError::NotRelative {
            path: rel.to_path_buf(),
        });
    }
    Ok(path)
}

pub fn existing_file(root: &Path, rel: &Path) -> Result<PathBuf, ConfineError> {
    let mut parts = rel.components().peekable();
    let mut path = root.to_path_buf();
    let mut seen = false;
    while let Some(component) = parts.next() {
        let Component::Normal(part) = component else {
            return Err(ConfineError::NotRelative {
                path: rel.to_path_buf(),
            });
        };
        seen = true;
        path.push(part);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            return Err(ConfineError::NotAFile {
                path: rel.to_path_buf(),
            });
        };
        if metadata.file_type().is_symlink() {
            return Err(ConfineError::Symlink {
                path: rel.to_path_buf(),
            });
        }
        if parts.peek().is_some() {
            if !metadata.is_dir() {
                return Err(ConfineError::NotADir {
                    path: rel.to_path_buf(),
                });
            }
        } else if !metadata.is_file() {
            return Err(ConfineError::NotAFile {
                path: rel.to_path_buf(),
            });
        }
    }
    if !seen {
        return Err(ConfineError::NotRelative {
            path: rel.to_path_buf(),
        });
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use crate::confined::{ConfineError, existing_file, resolve};
    use std::path::Path;

    #[test]
    fn resolve_and_existing_file_reject_parent_refs_symlinks_and_hardlinks() {
        let tmp = std::env::temp_dir().join(format!("crucible-confined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("root");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("dir/ok.txt"), "ok").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::hard_link(root.join("dir/ok.txt"), root.join("dir/hard.txt")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("linkfile")).unwrap();
        }

        assert!(matches!(
            resolve(&root, Path::new("../outside/secret.txt")),
            Err(ConfineError::NotRelative { .. })
        ));
        assert!(matches!(
            resolve(&root, Path::new("dir/hard.txt")),
            Err(ConfineError::HardLink { links: 2, .. })
        ));
        assert!(matches!(
            existing_file(&root, Path::new("dir/ok.txt")),
            Ok(p) if p == root.join("dir/ok.txt")
        ));
        assert!(matches!(
            existing_file(&root, Path::new("dir")),
            Err(ConfineError::NotAFile { .. })
        ));
        #[cfg(unix)]
        {
            assert!(matches!(
                existing_file(&root, Path::new("linkdir/secret.txt")),
                Err(ConfineError::Symlink { .. })
            ));
            assert!(matches!(
                existing_file(&root, Path::new("linkfile")),
                Err(ConfineError::Symlink { .. })
            ));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
