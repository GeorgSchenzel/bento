//! `copy` entries: a tar archive of a host file or dir, extracted in the box.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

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

/// Write an archive of host path `src` (not following its links) with its
/// top entry named `name`. Owners are root, as everything bento writes in
/// the box.
fn write_archive(src: &Path, name: &str, out: impl Write) -> Result<()> {
    let mut b = tar::Builder::new(out);
    b.follow_symlinks(false);
    add_tree(&mut b, src, Path::new(name))?;
    b.finish().context("writing the archive")?;
    Ok(())
}

/// Like write_archive, but the top entry is `src`'s target when it is a link
/// (for `copy` entries: home-manager's files are links into its store).
pub fn write_archive_following_top(src: &Path, name: &str, out: impl Write) -> Result<()> {
    let real = fs::canonicalize(src).with_context(|| format!("{}", src.display()))?;
    write_archive(&real, name, out)
}

fn sorted_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    v.sort();
    Ok(v)
}

fn add_tree<W: Write>(b: &mut tar::Builder<W>, path: &Path, rel: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("{}", path.display()))?;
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
        for child in sorted_dir(path)? {
            let child_rel = rel.join(child.file_name().unwrap());
            add_tree(b, &child, &child_rel)?;
        }
    } else if ft.is_symlink() {
        let target = fs::read_link(path)?;
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, rel, target)?;
    } else if ft.is_file() {
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(meta.len());
        let f = fs::File::open(path).with_context(|| format!("{}", path.display()))?;
        b.append_data(&mut h, rel, f)?;
    } else {
        eprintln!(
            "bento: warning: {}: not a file, dir or link, skipped",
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

    #[test]
    fn archives_keep_links_modes_and_root() {
        let d = std::env::temp_dir().join(format!("bento-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let src = d.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a"), "A").unwrap();
        fs::set_permissions(src.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../a", src.join("sub/l")).unwrap();
        symlink(&src, d.join("link")).unwrap();
        let mut buf = vec![];
        write_archive_following_top(&d.join("link"), "tree", &mut buf).unwrap();
        let mut got = vec![];
        for e in tar::Archive::new(&buf[..]).entries().unwrap() {
            let mut e = e.unwrap();
            let h = e.header().clone();
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (0, 0));
            let path = e.path().unwrap().to_string_lossy().into_owned();
            let mut data = String::new();
            e.read_to_string(&mut data).unwrap();
            let link = e
                .link_name()
                .unwrap()
                .map(|l| l.to_string_lossy().into_owned());
            got.push((path, h.mode().unwrap() & 0o777, data, link));
        }
        let find = |p: &str| got.iter().find(|g| g.0.trim_end_matches('/') == p).unwrap();
        assert_eq!(find("tree/a").1, 0o755);
        assert_eq!(find("tree/a").2, "A");
        // links inside are kept as links; only the top one is followed
        assert_eq!(find("tree/sub/l").3.as_deref(), Some("../a"));
        assert_eq!(got.len(), 4);
        fs::remove_dir_all(&d).unwrap();
    }
}
