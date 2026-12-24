//! How large a character may be to travel.

use crate::CharacterPackage;

impl CharacterPackage {
    /// The most bytes of its 3D model.
    pub const MAX_AVATAR: usize = 32 * 1024 * 1024;
    /// The most bytes of the whole package, as a message and as a file.
    pub const MAX_BYTES: usize = 48 * 1024 * 1024;
}
