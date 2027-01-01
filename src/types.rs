/// Errors used by the low-level littlefs operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidConfig,
    OutOfBounds,
    Corrupt,
    NotFound,
    AlreadyExists,
    NoAttribute,
    IsDir,
    NotDir,
    NotEmpty,
    BadFile,
    Invalid,
    InvalidPath,
    NameTooLong,
    FileTooLarge,
    Unsupported,
    NoSpace,
    NoMemory,
    Io,
}

pub type Result<T> = core::result::Result<T, Error>;

/// Error codes defined by the vendored littlefs v2.9 `enum lfs_error`.
/// Success (zero) and unrecognized device-specific codes are not errors here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum CError {
    Io = -5,
    Corrupt = -84,
    NotFound = -2,
    AlreadyExists = -17,
    NotDir = -20,
    IsDir = -21,
    NotEmpty = -39,
    BadFile = -9,
    FileTooLarge = -27,
    Invalid = -22,
    NoSpace = -28,
    NoMemory = -12,
    NoAttribute = -61,
    NameTooLong = -36,
}

impl CError {
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// Converts C errors to their direct Rust counterparts. Rust-specific
    /// errors remain distinguishable when converting in the other direction.
    pub const fn to_rust(self) -> Option<Error> {
        Some(match self {
            Self::Io => Error::Io,
            Self::Corrupt => Error::Corrupt,
            Self::NotFound => Error::NotFound,
            Self::AlreadyExists => Error::AlreadyExists,
            Self::NotDir => Error::NotDir,
            Self::IsDir => Error::IsDir,
            Self::NotEmpty => Error::NotEmpty,
            Self::BadFile => Error::BadFile,
            Self::Invalid => Error::Invalid,
            Self::FileTooLarge => Error::FileTooLarge,
            Self::NoSpace => Error::NoSpace,
            Self::NoMemory => Error::NoMemory,
            Self::NoAttribute => Error::NoAttribute,
            Self::NameTooLong => Error::NameTooLong,
        })
    }
}

impl TryFrom<i32> for CError {
    type Error = i32;

    fn try_from(code: i32) -> core::result::Result<Self, i32> {
        match code {
            -5 => Ok(Self::Io),
            -84 => Ok(Self::Corrupt),
            -2 => Ok(Self::NotFound),
            -17 => Ok(Self::AlreadyExists),
            -20 => Ok(Self::NotDir),
            -21 => Ok(Self::IsDir),
            -39 => Ok(Self::NotEmpty),
            -9 => Ok(Self::BadFile),
            -27 => Ok(Self::FileTooLarge),
            -22 => Ok(Self::Invalid),
            -28 => Ok(Self::NoSpace),
            -12 => Ok(Self::NoMemory),
            -61 => Ok(Self::NoAttribute),
            -36 => Ok(Self::NameTooLong),
            other => Err(other),
        }
    }
}

impl Error {
    /// Returns the matching C code only when the error has a direct C analogue.
    pub const fn c_error(&self) -> Option<CError> {
        Some(match self {
            Self::Io => CError::Io,
            Self::Corrupt => CError::Corrupt,
            Self::NotFound => CError::NotFound,
            Self::AlreadyExists => CError::AlreadyExists,
            Self::NotDir => CError::NotDir,
            Self::IsDir => CError::IsDir,
            Self::NotEmpty => CError::NotEmpty,
            Self::BadFile => CError::BadFile,
            Self::Invalid => CError::Invalid,
            Self::FileTooLarge => CError::FileTooLarge,
            Self::NoSpace => CError::NoSpace,
            Self::NoMemory => CError::NoMemory,
            Self::NoAttribute => CError::NoAttribute,
            Self::NameTooLong => CError::NameTooLong,
            Self::InvalidConfig | Self::OutOfBounds | Self::InvalidPath | Self::Unsupported => {
                return None;
            }
        })
    }
}

/// Physical geometry for a block device. `block_count` is the available device
/// capacity, not littlefs's optional configured or detected filesystem count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub block_size: usize,
    pub block_count: usize,
}

impl Config {
    pub const DEFAULT_CACHE_SIZE: usize = 256;

    #[cfg(feature = "std")]
    pub(crate) fn cache_size(self) -> usize {
        core::cmp::min(self.block_size, Self::DEFAULT_CACHE_SIZE)
    }
}
