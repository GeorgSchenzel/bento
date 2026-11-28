//! `copy` entries: a tar archive of a host file or dir (its links followed),
//! extracted in the box.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};

/// The last component, ignoring trailing slashes and a trailing `/.`.
pub fn base_name(p: &str) -> String {
    let t = p.trim_end_matches("/.").trim_end_matches('/');
    match t.rsplit_once('/') {
        Some((_, b)) => b.to_string(),
        None => t.to_string(),
    }
}

/// The dir a path is in (`.` for a bare name, `/` for a top-level one).
pub fn parent_of(p: &str) -> String {
    let t = p.trim_end_matches('/');
    match t.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((d, _)) => d.to_string(),
        None => ".".to_string(),
    }
}

/// One entry of a `copy` archive: a host path (links followed) and its
/// name in the archive.
pub struct Item {
    path: PathBuf,
    rel: PathBuf,
    meta: fs::Metadata,
}

/// What an archive of host path `src` holds, its top entry named `name`.
/// Every link is followed, the top one and those inside, so the box gets
/// regular files and dirs: the host's links (home-manager's into its nix
/// store) would dangle there. A dangling link or a link loop fails, naming
/// the path. Walked in full before anything goes to the box.
pub fn tree(src: &Path, name: &str) -> Result<Vec<Item>> {
    let mut out = vec![];
    walk(src, Path::new(name), &mut vec![], &mut out)?;
    Ok(out)
}

/// `dirs`: (device, inode) of the dirs above `path`, to tell a loop.
fn walk(path: &Path, rel: &Path, dirs: &mut Vec<(u64, u64)>, out: &mut Vec<Item>) -> Result<()> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            bail!("{}: a link loop", path.display())
        }
        Err(e) if e.kind() == ErrorKind::NotFound && fs::symlink_metadata(path).is_ok() => {
            bail!("{}: a dangling link", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
    };
    let id = (meta.dev(), meta.ino());
    if meta.is_dir() && dirs.contains(&id) {
        bail!("{}: a link loop", path.display());
    }
    let is_dir = meta.is_dir();
    out.push(Item {
        path: path.to_path_buf(),
        rel: rel.to_path_buf(),
        meta,
    });
    if is_dir {
        dirs.push(id);
        for child in sorted_dir(path)? {
            walk(&child, &rel.join(child.file_name().unwrap()), dirs, out)?;
        }
        dirs.pop();
    }
    Ok(())
}

/// Write the archive of `tree`'s items. Owners are root, as everything bento
/// writes in the box.
pub fn write_archive(items: &[Item], out: impl Write) -> Result<()> {
    let mut b = tar::Builder::new(out);
    for item in items {
        add(&mut b, item)?;
    }
    b.finish().context("writing the archive")?;
    Ok(())
}

fn sorted_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    v.sort();
    Ok(v)
}

fn add<W: Write>(b: &mut tar::Builder<W>, item: &Item) -> Result<()> {
    let (path, rel, meta) = (&item.path, &item.rel, &item.meta);
    let mut h = tar::Header::new_gnu();
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs()),
    );
    h.set_mode(meta.permissions().mode() & 0o7777);
    let ft = meta.file_type();
    if ft.is_dir() {
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        b.append_data(&mut h, rel, std::io::empty())?;
    } else if ft.is_file() {
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(meta.len());
        let f = fs::File::open(path).with_context(|| format!("{}", path.display()))?;
        b.append_data(&mut h, rel, f)?;
    } else {
        eprintln!(
            "bento: warning: {}: not a file or dir, skipped",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::os::unix::fs::symlink;

    #[test]
    fn guest_path_parts() {
        assert_eq!(parent_of("/a/b"), "/a");
        assert_eq!(parent_of("/b"), "/");
        assert_eq!(parent_of("b"), ".");
        assert_eq!(base_name("/a/b/"), "b");
        assert_eq!(base_name("/a/b/."), "b");
    }

    /// (path, mode, content, is a dir) of each entry, in order.
    fn entries(buf: &[u8]) -> Vec<(String, u32, String, bool)> {
        let mut got = vec![];
        for e in tar::Archive::new(buf).entries().unwrap() {
            let mut e = e.unwrap();
            let h = e.header().clone();
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (0, 0));
            let path = e.path().unwrap().to_string_lossy().into_owned();
            let path = path.trim_end_matches('/').to_string();
            let mut data = String::new();
            e.read_to_string(&mut data).unwrap();
            let dir = h.entry_type() == tar::EntryType::Directory;
            assert!(matches!(
                h.entry_type(),
                tar::EntryType::Regular | tar::EntryType::Directory
            ));
            got.push((path, h.mode().unwrap() & 0o777, data, dir));
        }
        got
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bento-copy-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src/sub")).unwrap();
        d
    }

    fn archive(src: &Path) -> Result<Vec<u8>> {
        let mut buf = vec![];
        write_archive(&tree(src, "tree")?, &mut buf)?;
        Ok(buf)
    }

    #[test]
    fn archives_follow_every_link_and_keep_modes() {
        let d = scratch("links");
        let src = d.join("src");
        fs::write(src.join("a"), "A").unwrap();
        fs::set_permissions(src.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        // outside the tree, as home-manager's links into its store
        fs::create_dir_all(d.join("store/dir")).unwrap();
        fs::write(d.join("store/file"), "F").unwrap();
        fs::write(d.join("store/dir/inner"), "I").unwrap();
        symlink("../a", src.join("sub/to-file")).unwrap();
        symlink(d.join("store/file"), src.join("abs-file")).unwrap();
        symlink(d.join("store/dir"), src.join("sub/to-dir")).unwrap();
        // the top link too
        symlink(&src, d.join("link")).unwrap();
        let got = entries(&archive(&d.join("link")).unwrap());
        let find = |p: &str| got.iter().find(|g| g.0 == p).unwrap_or_else(|| panic!("{p}: {got:?}"));
        assert!(find("tree").3);
        assert_eq!(find("tree/a").1, 0o755);
        assert_eq!(find("tree/a").2, "A");
        assert_eq!(find("tree/sub/to-file").2, "A");
        assert_eq!(find("tree/abs-file").2, "F");
        assert!(find("tree/sub/to-dir").3);
        assert_eq!(find("tree/sub/to-dir/inner").2, "I");
        assert_eq!(got.len(), 7);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_dangling_link_fails_naming_it() {
        let d = scratch("dangling");
        symlink(d.join("nowhere"), d.join("src/sub/gone")).unwrap();
        let err = format!("{:#}", archive(&d.join("src")).err().unwrap());
        assert!(err.contains("src/sub/gone: a dangling link"), "{err}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_link_loop_fails_naming_it() {
        let d = scratch("loop");
        // a link to a dir above it
        symlink("..", d.join("src/sub/up")).unwrap();
        let err = format!("{:#}", archive(&d.join("src")).err().unwrap());
        assert!(err.contains("src/sub/up: a link loop"), "{err}");
        fs::remove_file(d.join("src/sub/up")).unwrap();
        // links that lead to each other
        symlink("b", d.join("src/a")).unwrap();
        symlink("a", d.join("src/b")).unwrap();
        let err = format!("{:#}", archive(&d.join("src")).err().unwrap());
        assert!(err.contains("src/a: a link loop"), "{err}");
        fs::remove_dir_all(&d).unwrap();
    }
}
