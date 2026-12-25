//! The file system of the platform the tests run on.

#[cfg(unix)]
pub(crate) use platform_posix::PosixFileSystem as NativeFileSystem;
#[cfg(windows)]
pub(crate) use platform_windows::WindowsFileSystem as NativeFileSystem;
