//! OMA-FileTools core: OMA-Compare + OMA-Dupe + OMA-Renamer in one crate.
//! No Tauri dependency so the logic can be unit-tested headlessly.

pub mod common;
pub mod compare;
pub mod dupe;
pub mod renamer;
