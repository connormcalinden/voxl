//! Mirrors VoxlProtocol/FileNames.swift.

pub struct LocalName;
impl LocalName {
    pub const LIMIT: usize = 255;
    pub fn clean(_name: &str) -> String {
        "Untitled".into()
    }
    pub fn zip(folder: &str) -> String {
        format!("{}.zip", Self::clean(folder))
    }
    pub fn numbered(name: &str, n: usize) -> String {
        format!("{} {n}", Self::clean(name))
    }
}

pub struct RemoteName;
impl RemoteName {
    pub fn clean(name: &str, _os: Option<&str>) -> String {
        LocalName::clean(name)
    }
}
