//! Cheap identities for the metadata fast path. A same-length rewrite that
//! restores mtime still changes ctime on ordinary Unix filesystems; replacing
//! the inode also changes identity. Other targets should verify actual bytes
//! rather than relying on metadata-only hits.

use std::fs::Metadata;
use std::io;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    mtime: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_ns: i64,
}

impl FileStamp {
    pub(crate) fn from_metadata(meta: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: meta.len(),
            mtime: meta.modified()?,
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
            #[cfg(unix)]
            ctime: meta.ctime(),
            #[cfg(unix)]
            ctime_ns: meta.ctime_nsec(),
        })
    }

    /// This is not a content hash; timestamps/inode identity may be weak on
    /// unusual filesystems. Callers requiring verified bytes must read them.
    pub(crate) fn can_reuse(self, observed: Self) -> bool {
        cfg!(unix) && self == observed
    }
}
