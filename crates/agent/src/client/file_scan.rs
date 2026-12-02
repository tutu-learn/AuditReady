use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

/// Max changed files reported per period, most recent first.
const MAX_ENTRIES: usize = 500;

/// Max folder-activity rows reported per period, busiest first.
const MAX_FOLDERS: usize = 500;

/// Max deleted / renamed rows reported per period.
const MAX_DIFF_ENTRIES: usize = 500;

/// A file under the scan root that changed since the last watermark.
#[derive(Debug, Clone, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub size_bytes: u64,
    pub modified_at: DateTime<Utc>,
}

/// Per-folder write activity over the period: how many files under the folder
/// changed and when the newest change was. Aggregated from the full walk
/// (before the changed-file list is capped), so busy folders are not
/// undercounted.
#[derive(Debug, Clone, Serialize)]
pub struct FolderWrite {
    pub folder: String,
    pub write_count: u64,
    pub last_write_at: DateTime<Utc>,
}

/// A file that existed at the previous scan and is gone now (and was not
/// matched to a rename). Size and mtime are the last values we saw.
#[derive(Debug, Clone, Serialize)]
pub struct DeletedFile {
    pub path: String,
    pub size_bytes: u64,
    pub last_modified_at: DateTime<Utc>,
    pub detected_at: DateTime<Utc>,
}

/// A file that moved or was renamed since the previous scan.
#[derive(Debug, Clone, Serialize)]
pub struct RenamedFile {
    pub old_path: String,
    pub new_path: String,
    pub size_bytes: u64,
    pub detected_at: DateTime<Utc>,
}

/// Everything one scan produces.
#[derive(Debug, Default)]
pub struct ScanResult {
    pub changed: Vec<ChangedFile>,
    pub folder_writes: Vec<FolderWrite>,
    pub deleted: Vec<DeletedFile>,
    pub renamed: Vec<RenamedFile>,
}

/// What we remember about each file between scans.
#[derive(Debug, Clone)]
struct FileState {
    size: u64,
    modified: SystemTime,
    /// (device, inode) on Unix; `None` on Windows, where renames fall back to
    /// the size + mtime heuristic.
    id: Option<(u64, u64)>,
}

/// Stateful scanner. Keeps the previous walk's file snapshot so the next scan
/// can report deletions and renames, which a plain "mtime newer than X" walk
/// cannot see. The first scan only establishes the baseline: it reports no
/// deletions or renames.
#[derive(Default)]
pub struct FileScanner {
    previous: Option<HashMap<String, FileState>>,
}

impl FileScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Recursively walk `root`. Returns files modified after `since` (most
    /// recent first, capped at 500), per-folder write activity (busiest first,
    /// capped at 500), and files deleted or renamed since the last call.
    /// Directory names (or slash-separated relative paths) listed in
    /// `excluded` are skipped, as are symlinked directories.
    pub fn scan(&mut self, root: &Path, since: SystemTime, excluded: &[String]) -> ScanResult {
        let mut walk_out = WalkOutput::default();
        walk(root, root, since, excluded, &mut walk_out);

        let folder_writes = folder_write_summary(&walk_out.changed);
        let mut changed = walk_out.changed;
        changed.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
        changed.truncate(MAX_ENTRIES);

        let (deleted, renamed) = match &self.previous {
            Some(prev) => diff_snapshots(prev, &walk_out.current, &walk_out.unreadable),
            None => (Vec::new(), Vec::new()),
        };
        self.previous = Some(walk_out.current);

        ScanResult {
            changed,
            folder_writes,
            deleted,
            renamed,
        }
    }
}

#[derive(Default)]
struct WalkOutput {
    changed: Vec<ChangedFile>,
    /// Every file seen this walk.
    current: HashMap<String, FileState>,
    /// Directories (or entries' parents) we could not fully read. Files under
    /// them are not treated as deleted, since they are merely unseen.
    unreadable: Vec<String>,
}

/// Compare the previous and current snapshots. A removed path and an added
/// path are paired as a rename when they are the same file: same
/// (device, inode) and size where available, otherwise a unique
/// size + mtime match (renames preserve mtime).
fn diff_snapshots(
    prev: &HashMap<String, FileState>,
    current: &HashMap<String, FileState>,
    unreadable: &[String],
) -> (Vec<DeletedFile>, Vec<RenamedFile>) {
    let detected_at = Utc::now();

    let under_unreadable = |path: &str| unreadable.iter().any(|dir| path.starts_with(dir.as_str()));

    let mut removed: Vec<(&String, &FileState)> = prev
        .iter()
        .filter(|(p, _)| !current.contains_key(*p) && !under_unreadable(p))
        .collect();
    let added: Vec<(&String, &FileState)> = current
        .iter()
        .filter(|(p, _)| !prev.contains_key(*p))
        .collect();

    // Index added files for matching.
    let mut by_id: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    let mut by_sig: HashMap<(u64, SystemTime), Vec<usize>> = HashMap::new();
    for (i, (_, st)) in added.iter().enumerate() {
        if let Some(id) = st.id {
            by_id.entry(id).or_default().push(i);
        }
        by_sig.entry((st.size, st.modified)).or_default().push(i);
    }
    // How many removed files share each signature (to demand uniqueness).
    let mut removed_sig_count: HashMap<(u64, SystemTime), usize> = HashMap::new();
    for (_, st) in &removed {
        *removed_sig_count.entry((st.size, st.modified)).or_default() += 1;
    }

    let mut used = vec![false; added.len()];
    let mut renamed = Vec::new();
    let mut deleted = Vec::new();

    removed.sort_by(|a, b| a.0.cmp(b.0));
    for (old_path, st) in removed {
        let mut matched: Option<usize> = None;

        if let Some(id) = st.id {
            matched = by_id.get(&id).and_then(|cands| {
                cands
                    .iter()
                    .copied()
                    .find(|&i| !used[i] && added[i].1.size == st.size)
            });
        }
        if matched.is_none() && st.id.is_none() {
            let sig = (st.size, st.modified);
            if removed_sig_count.get(&sig) == Some(&1) {
                if let Some(cands) = by_sig.get(&sig) {
                    let free: Vec<usize> = cands.iter().copied().filter(|&i| !used[i]).collect();
                    if free.len() == 1 {
                        matched = Some(free[0]);
                    }
                }
            }
        }

        match matched {
            Some(i) => {
                used[i] = true;
                renamed.push(RenamedFile {
                    old_path: old_path.clone(),
                    new_path: added[i].0.clone(),
                    size_bytes: st.size,
                    detected_at,
                });
            }
            None => deleted.push(DeletedFile {
                path: old_path.clone(),
                size_bytes: st.size,
                last_modified_at: DateTime::<Utc>::from(st.modified),
                detected_at,
            }),
        }
    }

    deleted.truncate(MAX_DIFF_ENTRIES);
    renamed.truncate(MAX_DIFF_ENTRIES);
    (deleted, renamed)
}

fn folder_write_summary(changed: &[ChangedFile]) -> Vec<FolderWrite> {
    let mut by_folder: HashMap<String, FolderWrite> = HashMap::new();
    for f in changed {
        let folder = match f.path.rfind(|c| c == '/' || c == '\\') {
            Some(sep) if sep > 0 => &f.path[..sep],
            _ => f.path.as_str(),
        };
        let entry = by_folder
            .entry(folder.to_string())
            .or_insert_with(|| FolderWrite {
                folder: folder.to_string(),
                write_count: 0,
                last_write_at: f.modified_at,
            });
        entry.write_count += 1;
        if f.modified_at > entry.last_write_at {
            entry.last_write_at = f.modified_at;
        }
    }
    let mut out: Vec<FolderWrite> = by_folder.into_values().collect();
    out.sort_by(|a, b| b.write_count.cmp(&a.write_count));
    out.truncate(MAX_FOLDERS);
    out
}

#[cfg(unix)]
fn file_id(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_id(_metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Prefix used to test "is this path under that directory" without matching
/// siblings that merely share a name prefix.
fn dir_prefix(dir: &Path) -> String {
    let mut s = dir.to_string_lossy().to_string();
    if !s.ends_with('/') && !s.ends_with('\\') {
        s.push(std::path::MAIN_SEPARATOR);
    }
    s
}

fn walk(root: &Path, dir: &Path, since: SystemTime, excluded: &[String], out: &mut WalkOutput) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        // Unreadable directory (permissions); skip it and don't treat its
        // previously-seen files as deleted.
        out.unreadable.push(dir_prefix(dir));
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            out.unreadable.push(dir_prefix(dir));
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            out.unreadable.push(dir_prefix(dir));
            continue;
        };
        // Never follow symlinks: avoids loops outside the scan root.
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if is_excluded(root, &path, excluded) {
                continue;
            }
            walk(root, &path, since, excluded, out);
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                out.unreadable.push(dir_prefix(dir));
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                out.unreadable.push(dir_prefix(dir));
                continue;
            };
            let path_str = path.to_string_lossy().to_string();
            out.current.insert(
                path_str.clone(),
                FileState {
                    size: metadata.len(),
                    modified,
                    id: file_id(&metadata),
                },
            );
            if modified > since {
                out.changed.push(ChangedFile {
                    path: path_str,
                    size_bytes: metadata.len(),
                    modified_at: DateTime::<Utc>::from(modified),
                });
            }
        }
    }
}

/// Match excluded entries against the directory's own name and its
/// slash-normalized path relative to the scan root (so both `"node_modules"`
/// and `"Library/Caches"` work).
fn is_excluded(root: &Path, dir: &Path, excluded: &[String]) -> bool {
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string());
    let relative: Option<String> = dir
        .strip_prefix(root)
        .ok()
        .map(|p: &Path| p.to_string_lossy().replace('\\', "/"));
    excluded.iter().any(|ex| {
        let ex = ex.trim_matches(|c| c == '/' || c == '\\');
        Some(ex.to_string()) == name || relative.as_deref() == Some(ex)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("auditready-scan-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn reports_only_files_newer_than_watermark_and_skips_excluded() {
        let root = temp_root("changed");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::create_dir_all(root.join("Library/Caches")).unwrap();

        // An "old" file that exists before the watermark.
        std::fs::write(root.join("old.txt"), b"old").unwrap();
        let watermark = SystemTime::now();
        // Make sure "new" files get a strictly later mtime.
        std::thread::sleep(Duration::from_millis(20));

        std::fs::write(root.join("new.txt"), b"new").unwrap();
        std::fs::write(root.join("sub/nested.txt"), b"nested").unwrap();
        std::fs::write(root.join("node_modules/skip.txt"), b"skip").unwrap();
        std::fs::write(root.join("Library/Caches/skip.txt"), b"skip").unwrap();

        let excluded = vec!["node_modules".to_string(), "Library/Caches".to_string()];
        let mut scanner = FileScanner::new();
        let result = scanner.scan(&root, watermark, &excluded);
        let (changed, folder_writes) = (result.changed, result.folder_writes);
        let paths: Vec<PathBuf> = changed.iter().map(|f| PathBuf::from(&f.path)).collect();

        assert!(paths.contains(&root.join("new.txt")), "paths: {:?}", paths);
        assert!(
            paths.contains(&root.join("sub/nested.txt")),
            "paths: {:?}",
            paths
        );
        assert!(!paths.contains(&root.join("old.txt")), "paths: {:?}", paths);
        assert!(
            !paths.contains(&root.join("node_modules/skip.txt")),
            "paths: {:?}",
            paths
        );
        assert!(
            !paths.contains(&root.join("Library/Caches/skip.txt")),
            "paths: {:?}",
            paths
        );
        assert_eq!(changed.len(), 2);
        // Most recent first.
        assert!(changed[0].modified_at >= changed[1].modified_at);
        assert!(changed.iter().all(|f| f.size_bytes > 0));

        // The first scan is only a baseline: no deletions or renames.
        assert!(result.deleted.is_empty());
        assert!(result.renamed.is_empty());

        // Folder activity aggregates over the same walk: one row for the root
        // (new.txt) and one for sub/ (nested.txt); excluded dirs contribute
        // nothing.
        assert_eq!(folder_writes.len(), 2);
        assert!(folder_writes.iter().all(|f| f.write_count == 1));
        let nested_mtime = changed
            .iter()
            .find(|f| f.path.ends_with("nested.txt"))
            .unwrap()
            .modified_at;
        let sub = folder_writes
            .iter()
            .find(|f| f.folder.ends_with("sub"))
            .expect("sub folder row");
        assert_eq!(sub.last_write_at, nested_mtime);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn detects_deletions_and_renames() {
        let root = temp_root("diff");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a/gone.txt"), b"going away").unwrap();
        std::fs::write(root.join("a/rename-me.txt"), b"same content").unwrap();
        std::fs::write(root.join("a/move-me.txt"), b"moving file!").unwrap();
        std::fs::write(root.join("a/stay.txt"), b"stays").unwrap();

        let mut scanner = FileScanner::new();
        let baseline = scanner.scan(&root, SystemTime::now(), &[]);
        assert!(baseline.deleted.is_empty() && baseline.renamed.is_empty());

        std::fs::remove_file(root.join("a/gone.txt")).unwrap();
        std::fs::rename(root.join("a/rename-me.txt"), root.join("a/renamed.txt")).unwrap();
        std::fs::rename(root.join("a/move-me.txt"), root.join("b/move-me.txt")).unwrap();

        let result = scanner.scan(&root, SystemTime::now(), &[]);

        let deleted: Vec<&str> = result.deleted.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(deleted.len(), 1, "deleted: {:?}", deleted);
        assert!(deleted[0].ends_with("gone.txt"));
        assert_eq!(result.deleted[0].size_bytes, 10);

        assert_eq!(result.renamed.len(), 2, "renamed: {:?}", result.renamed);
        assert!(result
            .renamed
            .iter()
            .any(|r| r.old_path.ends_with("rename-me.txt") && r.new_path.ends_with("renamed.txt")));
        assert!(result.renamed.iter().any(|r| {
            r.old_path.ends_with("a/move-me.txt") && r.new_path.ends_with("b/move-me.txt")
        }));

        // Nothing changed since: the next scan is quiet.
        let quiet = scanner.scan(&root, SystemTime::now(), &[]);
        assert!(quiet.deleted.is_empty() && quiet.renamed.is_empty());

        std::fs::remove_dir_all(&root).ok();
    }
}
