use super::fs_meta::Info;
use super::fs_meta::info_of;
use super::fs_path::go_join;
use super::fs_path::os_basename;
use std::fs;
use std::path::Path;

pub(crate) enum Flow {
    Continue,
    SkipDir,
    Stop,
}

pub(crate) struct Node {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub info: Option<Info>,
}

pub(crate) fn walk_dir(root: &str, visitor: &mut dyn FnMut(&Node) -> Flow) {
    let Ok(md) = fs::symlink_metadata(root) else {
        return;
    };
    let info = info_of(&md, Path::new(root));
    let node = Node {
        path: root.to_string(),
        name: os_basename(root),
        is_dir: info.dir,
        info: Some(info),
    };
    walk_node(&node, visitor);
}

fn walk_node(node: &Node, visitor: &mut dyn FnMut(&Node) -> Flow) -> bool {
    match visitor(node) {
        Flow::Stop => return false,
        Flow::SkipDir => return true,
        Flow::Continue => {}
    }
    if !node.is_dir {
        return true;
    }
    let Ok(rd) = fs::read_dir(&node.path) else {
        return true;
    };
    let mut items: Vec<fs::DirEntry> = rd.filter_map(std::result::Result::ok).collect();
    items.sort_by_key(|entry| entry.file_name().to_string_lossy().into_owned());
    for ent in items {
        let name = ent.file_name().to_string_lossy().into_owned();
        let path = go_join(&node.path, &name);
        let info = ent.metadata().ok().map(|md| info_of(&md, &ent.path()));
        let is_dir = match &info {
            Some(entry_metadata) => entry_metadata.dir,
            None => ent.file_type().is_ok_and(|file_type| file_type.is_dir()),
        };
        let child = Node {
            path,
            name,
            is_dir,
            info,
        };
        if !walk_node(&child, visitor) {
            return false;
        }
    }
    true
}

pub(super) fn slash_depth(path: &str) -> i64 {
    crate::util::count_i64(path.replace('\\', "/").split('/').count())
}
