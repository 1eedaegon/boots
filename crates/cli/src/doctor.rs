use anyhow::{Context, Result};
#[cfg(unix)]
use std::collections::HashSet;
use std::fs::{self, Metadata};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub fn run(root: &Path) -> Result<()> {
    let mut scan = DiskUsage::default();
    let mut root_size = scan.bytes(&metadata(root)?);
    let mut directories = Vec::new();

    let mut children = children(root)?;
    children.sort_unstable();
    for child in children {
        let metadata = metadata(&child)?;
        if metadata.is_dir() {
            let bytes = scan.directory_size(&child, &metadata)?;
            directories.push((bytes, child));
        } else {
            root_size += scan.bytes(&metadata);
        }
    }
    directories.sort_unstable_by(|(left_size, left), (right_size, right)| {
        right_size.cmp(left_size).then_with(|| left.cmp(right))
    });
    let total = root_size + directories.iter().map(|(size, _)| size).sum::<u64>();
    println!("Disk usage ({})", root.display());
    for (bytes, dir) in directories {
        println!(
            "{:>11}  {}",
            human_size(bytes),
            dir.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    println!("{:>11}  Total", human_size(total));
    Ok(())
}

#[derive(Default)]
struct DiskUsage {
    #[cfg(unix)]
    counted_links: HashSet<(u64, u64)>,
}

impl DiskUsage {
    fn directory_size(&mut self, root: &Path, root_metadata: &Metadata) -> Result<u64> {
        let mut total = self.bytes(root_metadata);
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            for child in children(&dir)? {
                let metadata = metadata(&child)?;
                total += self.bytes(&metadata);
                if metadata.is_dir() {
                    pending.push(child);
                }
            }
        }
        Ok(total)
    }

    #[cfg(unix)]
    fn bytes(&mut self, metadata: &Metadata) -> u64 {
        if !metadata.is_dir()
            && metadata.nlink() > 1
            && !self.counted_links.insert((metadata.dev(), metadata.ino()))
        {
            return 0;
        }
        metadata.blocks() * 512
    }

    #[cfg(not(unix))]
    fn bytes(&mut self, metadata: &Metadata) -> u64 {
        metadata.len()
    }
}

fn metadata(path: &Path) -> Result<Metadata> {
    fs::symlink_metadata(path).with_context(|| format!("Reading {}", path.display()))
}

fn children(dir: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(dir)
        .with_context(|| format!("Listing {}", dir.display()))?
        .map(|entry| {
            entry
                .map(|item| item.path())
                .with_context(|| format!("Reading a directory entry in {}", dir.display()))
        })
        .collect()
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    for unit in UNITS {
        if size < 1024.0 || unit == "PiB" {
            return format!("{size:.1} {unit}");
        }
        size /= 1024.0;
    }
    unreachable!("Every u64 fits in these units")
}
