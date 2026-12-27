//! Keeping a replica's library in step with its source.

pub mod files;

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    /// Writes `body` to `root/relative`, creating the folders above it.
    pub(crate) fn write(root: &Path, relative: &str, body: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}
