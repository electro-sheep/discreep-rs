//! DISCReep: lossless DVD ripping into a Jellyfin-shaped library.
//!
//! The library holds all disc, media and naming logic; `main.rs` is only the GUI.

pub mod disc;
pub mod dvdcss;
pub mod ifo;
pub mod iso9660;
pub mod library;
pub mod media;
pub mod pipeline;
pub mod split;
pub mod tools;
