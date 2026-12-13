//! Core types for FUSE protocol.

use serde::{Deserialize, Serialize};

/// File attributes returned by the filesystem.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime_secs: i64,
    pub atime_nsecs: u32,
    pub mtime_secs: i64,
    pub mtime_nsecs: u32,
    pub ctime_secs: i64,
    pub ctime_nsecs: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

impl FileAttr {
    /// Create a new FileAttr with the given inode number and default values.
    pub fn new(ino: u64) -> Self {
        Self {
            ino,
            size: 0,
            blocks: 0,
            atime_secs: 0,
            atime_nsecs: 0,
            mtime_secs: 0,
            mtime_nsecs: 0,
            ctime_secs: 0,
            ctime_nsecs: 0,
            mode: 0,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
        }
    }

    /// Check if this is a directory.
    pub fn is_dir(&self) -> bool {
        (self.mode & libc::S_IFMT) == libc::S_IFDIR
    }

    /// Check if this is a regular file.
    pub fn is_file(&self) -> bool {
        (self.mode & libc::S_IFMT) == libc::S_IFREG
    }

    /// Check if this is a symbolic link.
    pub fn is_symlink(&self) -> bool {
        (self.mode & libc::S_IFMT) == libc::S_IFLNK
    }
}

/// Directory entry for readdir responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirEntry {
    pub ino: u64,
    /// Where a READDIR resumes to list the entries after this one: the host directory's own
    /// cookie (`d_off`), or the server's own `DOT_OFFSET` and `DOTDOT_OFFSET`.
    pub offset: u64,
    pub name: Vec<u8>,
    pub file_type: u8,
}

/// The offset of the server's "." entry: a READDIR from it lists ".." and then the host
/// directory from its start.
pub const DOT_OFFSET: u64 = 1;
/// The offset of the server's ".." entry: a READDIR from it lists the host directory from its
/// start. A host cookie of 1 or 2 would sit before the host's own "..", which no filesystem
/// that lists "." and ".." first hands out for another entry.
pub const DOTDOT_OFFSET: u64 = 2;

/// Directory entry with full attributes for readdirplus responses.
///
/// This combines the directory entry with full file attributes,
/// avoiding the need for separate lookup calls after readdir.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirEntryPlus {
    pub ino: u64,
    /// Where a READDIRPLUS resumes to list the entries after this one (`DirEntry::offset`).
    pub offset: u64,
    pub name: Vec<u8>,
    pub attr: FileAttr,
    pub generation: u64,
    pub attr_ttl_secs: u64,
    pub entry_ttl_secs: u64,
}

impl DirEntry {
    /// Create a new directory entry.
    pub fn new(ino: u64, offset: u64, name: impl Into<Vec<u8>>, file_type: u8) -> Self {
        Self {
            ino,
            offset,
            name: name.into(),
            file_type,
        }
    }

    /// Create a "." entry for the current directory.
    pub fn dot(ino: u64) -> Self {
        Self::new(ino, DOT_OFFSET, b".".to_vec(), file_type::DIR)
    }

    /// Create a ".." entry for the parent directory.
    pub fn dotdot(parent_ino: u64) -> Self {
        Self::new(parent_ino, DOTDOT_OFFSET, b"..".to_vec(), file_type::DIR)
    }
}

/// File type constants matching FUSE/dirent d_type values.
pub mod file_type {
    pub const UNKNOWN: u8 = 0;
    pub const FIFO: u8 = 1;
    pub const CHR: u8 = 2;
    pub const DIR: u8 = 4;
    pub const BLK: u8 = 6;
    pub const REG: u8 = 8;
    pub const LNK: u8 = 10;
    pub const SOCK: u8 = 12;

    /// Convert from stat mode to file type.
    pub fn from_mode(mode: u32) -> u8 {
        match mode & libc::S_IFMT {
            x if x == libc::S_IFDIR => DIR,
            x if x == libc::S_IFREG => REG,
            x if x == libc::S_IFLNK => LNK,
            x if x == libc::S_IFCHR => CHR,
            x if x == libc::S_IFBLK => BLK,
            x if x == libc::S_IFIFO => FIFO,
            x if x == libc::S_IFSOCK => SOCK,
            _ => UNKNOWN,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_attr_new() {
        let attr = FileAttr::new(42);
        assert_eq!(attr.ino, 42);
        assert_eq!(attr.nlink, 1);
        assert_eq!(attr.blksize, 4096);
    }

    #[test]
    fn test_dir_entry() {
        let dot = DirEntry::dot(1);
        assert_eq!(dot.name, b".");
        assert_eq!(dot.file_type, file_type::DIR);

        let dotdot = DirEntry::dotdot(1);
        assert_eq!(dotdot.name, b"..");
    }

    #[test]
    fn test_file_type_from_mode() {
        assert_eq!(file_type::from_mode(libc::S_IFDIR), file_type::DIR);
        assert_eq!(file_type::from_mode(libc::S_IFREG), file_type::REG);
        assert_eq!(file_type::from_mode(libc::S_IFLNK), file_type::LNK);
    }
}
