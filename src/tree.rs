//! Compact arena-based file tree.
//!
//! Invariant: a node's parent always has a smaller index than the node itself
//! (a node is only added after its parent). This lets us aggregate sizes
//! bottom-up with a single reverse pass and no recursion.

use rayon::prelude::*;
use std::path::{Path, PathBuf};

pub const NO_PARENT: u32 = u32::MAX;

pub struct Node {
    pub name: Box<str>,
    pub parent: u32,
    /// Logical size in bytes (aggregated for directories).
    pub size: u64,
    /// Number of files in this subtree (1 for a file).
    pub files: u64,
    /// Number of directories below this one (0 for a file).
    pub dirs: u64,
    pub children: Vec<u32>,
    pub is_dir: bool,
    /// The directory could not be read completely (e.g. access denied).
    pub error: bool,
}

impl Node {
    pub fn file(name: Box<str>, parent: u32, size: u64) -> Self {
        Node { name, parent, size, files: 1, dirs: 0, children: Vec::new(), is_dir: false, error: false }
    }

    pub fn dir(name: Box<str>, parent: u32) -> Self {
        Node { name, parent, size: 0, files: 0, dirs: 0, children: Vec::new(), is_dir: true, error: false }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Files,
    Dirs,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    /// Absolute path of the root node.
    pub root_path: PathBuf,
}

impl Tree {
    pub fn new(root_path: PathBuf) -> Self {
        let name: Box<str> = root_path.to_string_lossy().into();
        Tree { nodes: vec![Node::dir(name, NO_PARENT)], root_path }
    }

    /// Appends a node and links it to its parent. Returns its index.
    pub fn push(&mut self, node: Node) -> u32 {
        let idx = self.nodes.len() as u32;
        let parent = node.parent;
        self.nodes.push(node);
        if parent != NO_PARENT {
            self.nodes[parent as usize].children.push(idx);
        }
        idx
    }

    /// Sums file sizes and counts up the tree. Directory values must start at zero
    /// (files carry their own size/count). Only the MFT reader needs this; the
    /// directory walk keeps the totals up to date while it runs.
    #[cfg(any(windows, test))]
    pub fn aggregate(&mut self) {
        for i in (1..self.nodes.len()).rev() {
            let (size, files, dirs, is_dir) = {
                let n = &self.nodes[i];
                (n.size, n.files, n.dirs, n.is_dir)
            };
            let p = self.nodes[i].parent;
            if p == NO_PARENT {
                continue;
            }
            let parent = &mut self.nodes[p as usize];
            parent.size += size;
            parent.files += files;
            parent.dirs += dirs + is_dir as u64;
        }
    }

    pub fn sort(&mut self, key: SortKey, descending: bool) {
        let mut lists: Vec<Vec<u32>> =
            self.nodes.iter_mut().map(|n| std::mem::take(&mut n.children)).collect();
        let nodes = &self.nodes;
        lists
            .par_iter_mut()
            .filter(|c| c.len() > 1)
            .for_each(|c| c.sort_unstable_by(|&a, &b| cmp_nodes(nodes, a, b, key, descending)));
        for (n, c) in self.nodes.iter_mut().zip(lists) {
            n.children = c;
        }
    }

    /// Sorts the children of the given nodes only (used for the live view while scanning).
    pub fn sort_children_of(&mut self, parents: impl IntoIterator<Item = u32>, key: SortKey, descending: bool) {
        for p in parents {
            let mut c = std::mem::take(&mut self.nodes[p as usize].children);
            if c.len() > 1 {
                let nodes = &self.nodes;
                c.sort_unstable_by(|&a, &b| cmp_nodes(nodes, a, b, key, descending));
            }
            self.nodes[p as usize].children = c;
        }
    }

    pub fn full_path(&self, mut idx: u32) -> PathBuf {
        let mut parts = Vec::new();
        while idx != 0 && idx != NO_PARENT {
            let n = &self.nodes[idx as usize];
            parts.push(&*n.name);
            idx = n.parent;
        }
        let mut p: PathBuf = self.root_path.clone();
        for part in parts.iter().rev() {
            p.push(part);
        }
        p
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }
}

fn cmp_nodes(nodes: &[Node], a: u32, b: u32, key: SortKey, descending: bool) -> std::cmp::Ordering {
    let (na, nb) = (&nodes[a as usize], &nodes[b as usize]);
    let ord = match key {
        SortKey::Name => cmp_name(&na.name, &nb.name),
        SortKey::Size => na.size.cmp(&nb.size),
        SortKey::Files => na.files.cmp(&nb.files),
        SortKey::Dirs => na.dirs.cmp(&nb.dirs),
    };
    let ord = if descending { ord.reverse() } else { ord };
    ord.then_with(|| cmp_name(&na.name, &nb.name))
}

fn cmp_name(a: &str, b: &str) -> std::cmp::Ordering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}
