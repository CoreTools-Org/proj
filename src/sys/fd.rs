// one name for an owned or borrowed kernel handle: a file descriptor on unix, a handle on windows

#[cfg(unix)]
pub use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

#[cfg(windows)]
pub use self::win::{AsFd, BorrowedFd, OwnedFd};

#[cfg(windows)]
mod win {
    use std::os::windows::io::{AsHandle, BorrowedHandle, OwnedHandle};

    pub type OwnedFd = OwnedHandle;
    pub type BorrowedFd<'a> = BorrowedHandle<'a>;

    pub trait AsFd {
        fn as_fd(&self) -> BorrowedFd<'_>;
    }

    impl<T: AsHandle + ?Sized> AsFd for T {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.as_handle()
        }
    }
}
