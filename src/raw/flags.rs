//! request and reply flags.

pub use crate::raw::abi::FOPEN_CACHE_DIR;
pub use crate::raw::abi::FOPEN_DIRECT_IO;
pub use crate::raw::abi::FOPEN_KEEP_CACHE;
pub use crate::raw::abi::FOPEN_NOFLUSH;
pub use crate::raw::abi::FOPEN_NONSEEKABLE;
pub use crate::raw::abi::FOPEN_PARALLEL_DIRECT_WRITES;
pub use crate::raw::abi::FOPEN_STREAM;
pub use crate::raw::abi::FUSE_IOCTL_32BIT;
pub use crate::raw::abi::FUSE_IOCTL_COMPAT;
pub use crate::raw::abi::FUSE_IOCTL_DIR;
pub use crate::raw::abi::FUSE_IOCTL_MAX_IOV;
pub use crate::raw::abi::FUSE_IOCTL_RETRY;
pub use crate::raw::abi::FUSE_IOCTL_UNRESTRICTED;
pub use crate::raw::abi::FUSE_POLL_SCHEDULE_NOTIFY;
pub use crate::raw::abi::FUSE_READ_LOCKOWNER;
pub use crate::raw::abi::FUSE_WRITE_CACHE;
pub use crate::raw::abi::FUSE_WRITE_LOCKOWNER;

// INIT flags, to read `ConnectionInfo::flags`.
#[cfg(target_os = "linux")]
pub use crate::raw::abi::FUSE_EXPLICIT_INVAL_DATA;
#[cfg(feature = "file-lock")]
pub use crate::raw::abi::FUSE_POSIX_LOCKS;
#[cfg(target_os = "macos")]
pub use crate::raw::abi::{
    FUSE_ALLOCATE, FUSE_CASE_INSENSITIVE, FUSE_EXCHANGE_DATA, FUSE_VOL_RENAME, FUSE_XTIMES,
};
pub use crate::raw::abi::{
    FUSE_ASYNC_DIO, FUSE_ASYNC_READ, FUSE_ATOMIC_O_TRUNC, FUSE_AUTO_INVAL_DATA, FUSE_BIG_WRITES,
    FUSE_DO_READDIRPLUS, FUSE_DONT_MASK, FUSE_EXPORT_SUPPORT, FUSE_FILE_OPS, FUSE_HANDLE_KILLPRIV,
    FUSE_NO_OPEN_SUPPORT, FUSE_PARALLEL_DIROPS, FUSE_POSIX_ACL, FUSE_READDIRPLUS_AUTO,
    FUSE_WRITEBACK_CACHE,
};
// macFUSE has no splice, and it uses bits 22 to 24 (`FUSE_MAX_PAGES`, `FUSE_CACHE_SYMLINKS` and
// `FUSE_NO_OPENDIR_SUPPORT`) for other features.
#[cfg(not(target_os = "macos"))]
pub use crate::raw::abi::{
    FUSE_CACHE_SYMLINKS, FUSE_MAX_PAGES, FUSE_NO_OPENDIR_SUPPORT, FUSE_SPLICE_MOVE,
    FUSE_SPLICE_READ, FUSE_SPLICE_WRITE,
};
