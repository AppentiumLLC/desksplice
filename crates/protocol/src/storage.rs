use serde::{Deserialize, Serialize};

pub const STORAGE_MAX_CHUNK_BYTES: u32 = 1024 * 1024; // 1 MiB per RPC chunk

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareInfo {
    pub id: String,
    pub name: String,
    pub read_only: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageAttr {
    pub kind: FileKind,
    pub size: u64,
    pub modified_ms: u64,
    pub created_ms: u64,
    pub readonly: bool,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDirEntry {
    pub name: String,
    pub attr: StorageAttr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageErrorCode {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    ReadOnly,
    InvalidPath,
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageRequest {
    ListShares,
    Stat {
        share: String,
        path: String,
    },
    ReadDir {
        share: String,
        path: String,
    },
    Read {
        share: String,
        path: String,
        offset: u64,
        len: u32,
    },
    Write {
        share: String,
        path: String,
        offset: u64,
        data: Vec<u8>,
        truncate: bool,
    },
    CreateFile {
        share: String,
        path: String,
        truncate: bool,
    },
    MkDir {
        share: String,
        path: String,
    },
    Remove {
        share: String,
        path: String,
        recursive: bool,
    },
    Rename {
        share: String,
        from: String,
        to: String,
        overwrite: bool,
    },
    Truncate {
        share: String,
        path: String,
        size: u64,
    },
    SetModified {
        share: String,
        path: String,
        modified_ms: u64,
    },
    ReadLink {
        share: String,
        path: String,
    },
    StatFs {
        share: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageResponse {
    Shares(Vec<ShareInfo>),
    Attr(StorageAttr),
    DirEntries(Vec<StorageDirEntry>),
    Data { data: Vec<u8>, eof: bool },
    Written { bytes: u32, attr: StorageAttr },
    LinkTarget(String),
    FsStats { total_bytes: u64, free_bytes: u64 },
    Ok,
    Err {
        code: StorageErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageEvent {
    SharesUpdated(Vec<ShareInfo>),
    Invalidated { share: String, path: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode_frame, encode_frame};

    #[test]
    fn roundtrips_storage_rpc_frames() {
        let req = StorageRequest::Write {
            share: "SSD-Code".into(),
            path: "flutter_app/lib/main.dart".into(),
            offset: 0,
            data: b"void main() {}".to_vec(),
            truncate: true,
        };
        let encoded = encode_frame(&req).unwrap();
        let decoded: StorageRequest = decode_frame(&encoded).unwrap();
        assert_eq!(req, decoded);

        let resp = StorageResponse::DirEntries(vec![StorageDirEntry {
            name: "main.dart".into(),
            attr: StorageAttr {
                kind: FileKind::File,
                size: 14,
                modified_ms: 1_700_000_000_000,
                created_ms: 1_700_000_000_000,
                readonly: false,
                executable: false,
            },
        }]);
        let encoded = encode_frame(&resp).unwrap();
        let decoded: StorageResponse = decode_frame(&encoded).unwrap();
        assert_eq!(resp, decoded);
    }
}
