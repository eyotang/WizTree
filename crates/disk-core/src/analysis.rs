//! Linear descendant summaries and a reusable file-extension index.
use crate::Snapshot;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct NodeSummary {
    /// Descendant files, excluding this node itself.
    pub files: u64,
    /// Descendant directories, excluding this node itself.
    pub dirs: u64,
}
#[derive(Clone, Debug)]
pub struct ExtensionStat {
    /// Lowercase without a leading dot; empty means no extension.
    pub extension: String,
    pub files: u64,
    pub size: u64,
    pub allocated: u64,
    /// Arena IDs; full paths are reconstructed on demand via Snapshot::path.
    pub file_ids: Vec<usize>,
}
#[derive(Clone, Debug)]
pub struct AnalysisIndex {
    pub nodes: Vec<NodeSummary>,
    /// All extensions in descending logical-size order.
    pub extensions: Vec<ExtensionStat>,
    extension_lookup: HashMap<String, usize>,
}
fn file_extension(name: &std::ffi::OsStr) -> String {
    Path::new(name)
        .extension()
        .map_or_else(String::new, |value| value.to_string_lossy().to_lowercase())
}

impl AnalysisIndex {
    /// Descendant aggregation is O(n); extension grouping is expected O(n).
    /// Sorting the e extension groups costs O(e log e).
    pub fn new(snapshot: &Snapshot) -> Self {
        let mut nodes = vec![NodeSummary::default(); snapshot.nodes.len()];
        let mut groups: HashMap<String, ExtensionStat> = HashMap::new();
        for (id, node) in snapshot.live_nodes() {
            if node.is_dir {
                continue;
            }
            let extension = file_extension(&node.name);
            let group = groups
                .entry(extension.clone())
                .or_insert_with(|| ExtensionStat {
                    extension,
                    files: 0,
                    size: 0,
                    allocated: 0,
                    file_ids: Vec::new(),
                });
            group.files += 1;
            group.size = group.size.saturating_add(node.size);
            group.allocated = group.allocated.saturating_add(node.allocated);
            group.file_ids.push(id);
        }
        for id in (0..snapshot.nodes.len()).rev() {
            if let Some(parent) = snapshot.nodes[id].parent {
                let summary = nodes[id];
                nodes[parent].files = nodes[parent]
                    .files
                    .saturating_add(summary.files + u64::from(!snapshot.nodes[id].is_dir));
                nodes[parent].dirs = nodes[parent]
                    .dirs
                    .saturating_add(summary.dirs + u64::from(snapshot.nodes[id].is_dir));
            }
        }
        let mut index = Self {
            nodes,
            extensions: groups.into_values().collect(),
            extension_lookup: HashMap::new(),
        };
        index.sort_extensions();
        index
    }

    fn sort_extensions(&mut self) {
        self.extensions.sort_unstable_by(|a, b| {
            b.size
                .cmp(&a.size)
                .then_with(|| a.extension.cmp(&b.extension))
        });
        self.extension_lookup = self
            .extensions
            .iter()
            .enumerate()
            .map(|(id, stat)| (stat.extension.clone(), id))
            .collect();
    }

    /// Apply successful trash operations to the corresponding snapshot, keeping
    /// surviving IDs stable. Visit only removed subtrees and their parent chains.
    pub fn remove_subtrees(&mut self, snapshot: &mut Snapshot, roots: &[usize]) {
        let mut parents = HashSet::new();
        let mut affected_types = HashMap::new();
        let mut stack = Vec::new();
        for &root in roots {
            let Some(parent) = snapshot.nodes.get(root).and_then(|n| n.parent) else {
                continue; // root, stale ID, or already removed with an ancestor
            };
            parents.insert(parent);
            let node = &snapshot.nodes[root];
            let (size, allocated) = (node.size, node.allocated);
            let files = self.nodes[root].files + u64::from(!node.is_dir);
            let dirs = self.nodes[root].dirs + u64::from(node.is_dir);
            snapshot.files -= files;
            snapshot.dirs -= dirs;
            let mut ancestor = Some(parent);
            while let Some(id) = ancestor {
                let node = &mut snapshot.nodes[id];
                node.size = node.size.saturating_sub(size);
                node.allocated = node.allocated.saturating_sub(allocated);
                self.nodes[id].files -= files;
                self.nodes[id].dirs -= dirs;
                ancestor = node.parent;
            }

            stack.push(root);
            while let Some(id) = stack.pop() {
                let node = &mut snapshot.nodes[id];
                if node.parent.take().is_none() {
                    continue;
                }
                if !node.is_dir {
                    let ext = file_extension(&node.name);
                    let group = self.extension_lookup[&ext];
                    let stat = &mut self.extensions[group];
                    stat.files -= 1;
                    stat.size = stat.size.saturating_sub(node.size);
                    stat.allocated = stat.allocated.saturating_sub(node.allocated);
                    affected_types.insert(group, id);
                }
                stack.extend(std::mem::take(&mut node.children));
                node.name = Default::default();
                node.size = 0;
                node.allocated = 0;
                self.nodes[id] = NodeSummary::default();
            }
        }
        // Batch siblings so each affected list is edited only once.
        for parent in parents {
            let mut children = std::mem::take(&mut snapshot.nodes[parent].children);
            children.retain(|&id| snapshot.contains_node(id));
            snapshot.nodes[parent].children = children;
        }
        if !affected_types.is_empty() {
            for (group, last_removed) in affected_types {
                let stat = &mut self.extensions[group];
                // File IDs are ordered by the original arena walk. A single
                // removal need not visit every file with the same extension.
                if stat.file_ids.len() as u64 == stat.files + 1 {
                    let pos = stat.file_ids.binary_search(&last_removed).unwrap();
                    stat.file_ids.remove(pos);
                } else {
                    stat.file_ids.retain(|&id| snapshot.contains_node(id));
                }
            }
            self.extensions.retain(|stat| stat.files != 0);
            self.sort_extensions();
        }
    }

    pub fn extension(&self, extension: &str) -> Option<&ExtensionStat> {
        self.extension_lookup
            .get(&extension.trim_start_matches('.').to_lowercase())
            .map(|id| &self.extensions[*id])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Progress, ScanOptions, scan};
    use std::{
        fs,
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };
    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            static ID: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "disk-analysis-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn nested_counts_all_file_extensions_and_real_modified_times() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.join("nested/deep")).unwrap();
        fs::create_dir_all(fixture.0.join("empty")).unwrap();
        for (name, size) in [
            ("one.RS", 3),
            ("nested/two.rs", 7),
            ("nested/deep/archive.TAR.GZ", 11),
            ("README", 13),
            (".gitignore", 17),
        ] {
            fs::write(fixture.0.join(name), vec![0u8; size]).unwrap();
        }
        let expected_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_650_000_000);
        fs::File::options()
            .write(true)
            .open(fixture.0.join("one.RS"))
            .unwrap()
            .set_modified(expected_time)
            .unwrap();
        let snapshot = scan(
            &fixture.0,
            &ScanOptions { workers: 4 },
            &AtomicBool::new(false),
            &Progress::default(),
        )
        .unwrap();
        let index = AnalysisIndex::new(&snapshot);
        assert_eq!(index.nodes[0], NodeSummary { files: 5, dirs: 3 });
        let nested = snapshot
            .nodes
            .iter()
            .position(|n| n.name == "nested")
            .unwrap();
        assert_eq!(index.nodes[nested], NodeSummary { files: 2, dirs: 1 });
        let empty = snapshot
            .nodes
            .iter()
            .position(|n| n.name == "empty")
            .unwrap();
        assert_eq!(index.nodes[empty], NodeSummary::default());
        let rs = index.extension(".Rs").unwrap();
        assert_eq!((rs.files, rs.size), (2, 10));
        assert_eq!(rs.file_ids.len(), 2);
        assert!(rs.file_ids.iter().all(|id| !snapshot.nodes[*id].is_dir));
        assert_eq!(index.extension("").unwrap().files, 2);
        assert_eq!(index.extension("gz").unwrap().size, 11);
        assert!(index.extension("missing").is_none());
        assert_eq!(
            index.extensions.iter().map(|e| e.files).sum::<u64>(),
            snapshot.files
        );
        assert_eq!(
            index.extensions.iter().map(|e| e.size).sum::<u64>(),
            snapshot.nodes[0].size
        );
        assert_eq!(
            index.extensions.iter().map(|e| e.allocated).sum::<u64>(),
            snapshot.nodes[0].allocated
        );
        let one = snapshot
            .nodes
            .iter()
            .position(|n| n.name == "one.RS")
            .unwrap();
        assert_eq!(snapshot.nodes[one].modified, Some(expected_time));
        assert_eq!(index.nodes[one], NodeSummary::default());
        let directory_time = snapshot.nodes[nested].modified.unwrap();
        let actual_directory_time = fs::metadata(fixture.0.join("nested"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            directory_time
                .duration_since(actual_directory_time)
                .or_else(|_| actual_directory_time.duration_since(directory_time))
                .unwrap()
                < Duration::from_secs(2)
        );
    }
}
