//! Wire protocol for FUSE-over-pipe/socket communication.
//!
//! This module provides the serialization format and types for
//! communication between FUSE clients and filesystem servers.
//!
//! # Architecture
//!
//! The protocol supports a single multiplexed connection where multiple
//! FUSE reader threads can share one socket. Each request includes a
//! `reader_id` that identifies which thread sent the request, allowing
//! responses to be routed back correctly.
//!
//! # Frame Format
//!
//! ```text
//! +----------+---------+
//! |  length  | payload |
//! | (4 bytes)| (N bytes)|
//! +----------+---------+
//! ```
//!
//! Messages are length-prefixed with a big-endian u32, followed by
//! a `WireRequest` or `WireResponse` encoded by [`to_bytes`].

mod request;
mod response;
mod types;
mod wire;

pub use request::VolumeRequest;
pub use response::VolumeResponse;
pub use types::{file_type, DirEntry, DirEntryPlus, FileAttr, DOTDOT_OFFSET, DOT_OFFSET};
pub use wire::{
    now_nanos, read_message, read_message_async, write_message, write_message_async, Span,
    WireRequest, WireResponse, MAX_MESSAGE_SIZE,
};

/// The version of the messages between a map's FUSE client (fc-agent) and its server (fcvm).
/// A frame does not carry it: each side decodes with the types it was built with, so an fc-agent
/// restored from a snapshot has to find an fcvm of the same version. A snapshot records it, and
/// fcvm refuses one that records another. Raise it with every change of [`VolumeRequest`],
/// [`VolumeResponse`] or what they hold that changes a message's bytes or its meaning;
/// `the_messages_of_this_version_keep_their_bytes` fails when the bytes change.
///
/// 1: before versions were recorded. 2: READDIR carries the directory's handle, and each entry
/// the offset after it (#2547).
pub const VOLUME_MESSAGES_VERSION: u32 = 2;

/// Encode `value` as a frame's payload: bincode with its legacy configuration (little
/// endian, fixed-width integers, no size limit), which is the encoding bincode 1 used.
pub fn to_bytes<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, bincode::error::EncodeError> {
    bincode::serde::encode_to_vec(value, bincode::config::legacy())
}

/// Decode a frame's payload written by [`to_bytes`]. Bytes after the value are ignored.
pub fn from_bytes<T: serde::de::DeserializeOwned>(
    data: &[u8],
) -> Result<T, bincode::error::DecodeError> {
    bincode::serde::decode_from_slice(data, bincode::config::legacy()).map(|(value, _)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_roundtrip() {
        // Test a complete request/response roundtrip
        let req = WireRequest::new(
            1,
            0,
            VolumeRequest::Read {
                ino: 2,
                fh: 3,
                offset: 0,
                size: 4096,
                uid: 0,
                gid: 0,
                pid: 0,
            },
        );

        let encoded = req.encode().unwrap();
        let decoded = WireRequest::decode(&encoded[4..]).unwrap();

        assert_eq!(req.unique, decoded.unique);
        assert_eq!(req.reader_id, decoded.reader_id);

        let resp = WireResponse::new(
            1,
            0,
            VolumeResponse::Data {
                data: vec![1, 2, 3, 4],
            },
        );

        let encoded = resp.encode().unwrap();
        let decoded = WireResponse::decode(&encoded[4..]).unwrap();

        assert_eq!(resp.unique, decoded.unique);
        assert_eq!(resp.response.data(), decoded.response.data());
    }

    /// One request of every kind. The match has no wildcard, so a new kind does not compile
    /// until it is here.
    fn every_request() -> Vec<VolumeRequest> {
        use VolumeRequest::*;
        let (name, uid, gid, pid) = (b"name".to_vec(), 1000, 1001, 4242);
        let requests = vec![
            Lookup {
                parent: 1,
                name: name.clone(),
                uid,
                gid,
                pid,
            },
            Getattr { ino: 2 },
            Setattr {
                ino: 3,
                mode: Some(0o644),
                uid: Some(5),
                gid: Some(6),
                size: Some(7),
                atime_secs: Some(-8),
                atime_nsecs: Some(9),
                atime_now: true,
                mtime_secs: Some(-10),
                mtime_nsecs: Some(11),
                mtime_now: false,
                fh: Some(12),
                caller_uid: uid,
                caller_gid: gid,
                caller_pid: pid,
            },
            Readdir {
                ino: 4,
                fh: 5,
                offset: 6,
                uid,
                gid,
                pid,
            },
            Mkdir {
                parent: 5,
                name: name.clone(),
                mode: 0o755,
                uid,
                gid,
                pid,
            },
            Mknod {
                parent: 6,
                name: name.clone(),
                mode: 0o600,
                rdev: 7,
                uid,
                gid,
                pid,
            },
            Rmdir {
                parent: 7,
                name: name.clone(),
                uid,
                gid,
                pid,
            },
            Create {
                parent: 8,
                name: name.clone(),
                mode: 0o640,
                flags: 9,
                uid,
                gid,
                pid,
            },
            Open {
                ino: 9,
                flags: 10,
                uid,
                gid,
                pid,
            },
            Read {
                ino: 10,
                fh: 11,
                offset: 12,
                size: 13,
                uid,
                gid,
                pid,
            },
            Write {
                ino: 11,
                fh: 12,
                offset: 13,
                data: b"data".to_vec(),
                uid,
                gid,
                pid,
            },
            Release { ino: 12, fh: 13 },
            Flush { ino: 13, fh: 14 },
            Fsync {
                ino: 14,
                fh: 15,
                datasync: true,
            },
            Unlink {
                parent: 15,
                name: name.clone(),
                uid,
                gid,
                pid,
            },
            Rename {
                parent: 16,
                name: name.clone(),
                newparent: 17,
                newname: b"new".to_vec(),
                flags: 18,
                uid,
                gid,
                pid,
            },
            Symlink {
                parent: 17,
                name: name.clone(),
                target: b"target".to_vec(),
                uid,
                gid,
                pid,
            },
            Readlink { ino: 18 },
            Link {
                ino: 19,
                newparent: 20,
                newname: b"new".to_vec(),
                uid,
                gid,
                pid,
            },
            Access {
                ino: 20,
                mask: 4,
                uid,
                gid,
                pid,
            },
            Statfs { ino: 21 },
            Opendir {
                ino: 22,
                flags: 23,
                uid,
                gid,
                pid,
            },
            Releasedir { ino: 23, fh: 24 },
            Fsyncdir {
                ino: 24,
                fh: 25,
                datasync: false,
            },
            Setxattr {
                ino: 25,
                name: name.clone(),
                value: b"value".to_vec(),
                flags: 26,
                uid,
                gid,
                pid,
            },
            Getxattr {
                ino: 26,
                name: name.clone(),
                size: 27,
                uid,
                gid,
                pid,
            },
            Listxattr {
                ino: 27,
                size: 28,
                uid,
                gid,
                pid,
            },
            Removexattr {
                ino: 28,
                name,
                uid,
                gid,
                pid,
            },
            Fallocate {
                ino: 29,
                fh: 30,
                offset: 31,
                length: 32,
                mode: 33,
            },
            Lseek {
                ino: 30,
                fh: 31,
                offset: -32,
                whence: 33,
            },
            Getlk {
                ino: 31,
                fh: 32,
                lock_owner: 33,
                start: 34,
                end: 35,
                typ: -36,
                pid,
            },
            Setlk {
                ino: 32,
                fh: 33,
                lock_owner: 34,
                start: 35,
                end: 36,
                typ: 37,
                pid,
                sleep: true,
            },
            Readdirplus {
                ino: 33,
                fh: 34,
                offset: 35,
                uid,
                gid,
                pid,
            },
            CopyFileRange {
                ino_in: 34,
                fh_in: 35,
                offset_in: 36,
                ino_out: 37,
                fh_out: 38,
                offset_out: 39,
                len: 40,
                flags: 41,
            },
            RemapFileRange {
                ino_in: 35,
                fh_in: 36,
                offset_in: 37,
                ino_out: 38,
                fh_out: 39,
                offset_out: 40,
                len: 41,
                remap_flags: 42,
            },
            Forget {
                ino: 36,
                nlookup: 37,
            },
            BatchForget {
                inodes: vec![(37, 38), (39, 40)],
            },
        ];
        for request in &requests {
            match request {
                Lookup { .. } | Getattr { .. } | Setattr { .. } | Readdir { .. } => {}
                Mkdir { .. } | Mknod { .. } | Rmdir { .. } | Create { .. } | Open { .. } => {}
                Read { .. } | Write { .. } | Release { .. } | Flush { .. } | Fsync { .. } => {}
                Unlink { .. } | Rename { .. } | Symlink { .. } | Readlink { .. } => {}
                Link { .. } | Access { .. } | Statfs { .. } | Opendir { .. } => {}
                Releasedir { .. } | Fsyncdir { .. } | Setxattr { .. } | Getxattr { .. } => {}
                Listxattr { .. } | Removexattr { .. } | Fallocate { .. } | Lseek { .. } => {}
                Getlk { .. } | Setlk { .. } | Readdirplus { .. } | CopyFileRange { .. } => {}
                RemapFileRange { .. } | Forget { .. } | BatchForget { .. } => {}
            }
        }
        requests
    }

    /// One response of every kind, as `every_request`.
    fn every_response() -> Vec<VolumeResponse> {
        use VolumeResponse::*;
        let attr = FileAttr {
            ino: 1,
            size: 2,
            blocks: 3,
            atime_secs: -4,
            atime_nsecs: 5,
            mtime_secs: -6,
            mtime_nsecs: 7,
            ctime_secs: -8,
            ctime_nsecs: 9,
            mode: 10,
            nlink: 11,
            uid: 12,
            gid: 13,
            rdev: 14,
            blksize: 15,
        };
        let responses = vec![
            Attr {
                attr: attr.clone(),
                ttl_secs: 1,
            },
            Entry {
                attr: attr.clone(),
                generation: 2,
                ttl_secs: 3,
            },
            Created {
                attr: attr.clone(),
                generation: 3,
                ttl_secs: 4,
                fh: 5,
                flags: 6,
            },
            Data {
                data: b"data".to_vec(),
            },
            Written { size: 5 },
            Opened { fh: 6, flags: 7 },
            Openeddir { fh: 7 },
            DirEntries {
                entries: vec![DirEntry::new(8, 9, "entry", file_type::REG)],
            },
            DirEntriesPlus {
                entries: vec![DirEntryPlus {
                    ino: 9,
                    offset: 10,
                    name: b"entry".to_vec(),
                    attr,
                    generation: 11,
                    attr_ttl_secs: 12,
                    entry_ttl_secs: 13,
                }],
            },
            Symlink {
                target: b"target".to_vec(),
            },
            Statfs {
                blocks: 11,
                bfree: 12,
                bavail: 13,
                files: 14,
                ffree: 15,
                bsize: 16,
                namelen: 17,
                frsize: 18,
            },
            Xattr {
                data: b"value".to_vec(),
            },
            XattrSize { size: 13 },
            Lseek { offset: 14 },
            Lock {
                start: 15,
                end: 16,
                typ: -17,
                pid: 18,
            },
            Ok,
            Error { errno: 17 },
        ];
        for response in &responses {
            match response {
                Attr { .. } | Entry { .. } | Created { .. } | Data { .. } | Written { .. } => {}
                Opened { .. } | Openeddir { .. } | DirEntries { .. } => {}
                DirEntriesPlus { .. } | Symlink { .. } | Statfs { .. } | Xattr { .. } => {}
                XattrSize { .. } | Lseek { .. } | Lock { .. } | Ok | Error { .. } => {}
            }
        }
        responses
    }

    /// A guest's fc-agent outlives its fcvm in a snapshot, and neither side of a map says which
    /// types it was built with, so a message whose bytes change needs a new
    /// `VOLUME_MESSAGES_VERSION`: a READDIR that gained a field left restored guests
    /// reconnecting forever. When this fails, raise the version and put the new digest beside it.
    #[test]
    fn the_messages_of_this_version_keep_their_bytes() {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for (index, request) in every_request().into_iter().enumerate() {
            let frame = WireRequest::with_groups(1, 2, request, vec![3]);
            let bytes = frame.encode().unwrap();
            // Length, `unique` and `reader_id`, then the kind's number: every kind, in order.
            assert_eq!(bytes[16..20], (index as u32).to_le_bytes(), "{frame:?}");
            digest.update(&bytes);
        }
        for (index, response) in every_response().into_iter().enumerate() {
            let frame = WireResponse::new(1, 2, response);
            let bytes = frame.encode().unwrap();
            assert_eq!(bytes[16..20], (index as u32).to_le_bytes(), "{frame:?}");
            digest.update(&bytes);
        }
        assert_eq!(
            (
                VOLUME_MESSAGES_VERSION,
                hex::encode(digest.finalize()).as_str()
            ),
            (
                2,
                "493d5ac46f7cc5dc77e8a68474ee6bdbb1846a1dd90d3deb890e95ed569b6aa2"
            ),
            "the bytes of the messages changed: raise VOLUME_MESSAGES_VERSION"
        );
    }
}
