//! DISCReep: lossless DVD ripping into a Jellyfin-shaped library.
//!
//! The library holds all disc, media and naming logic; `main.rs` is only the GUI.

pub mod accuraterip;
pub mod cd;
pub mod disc;
pub mod dvdcss;
pub mod films;
pub mod identity;
pub mod ifo;
pub mod iso9660;
pub mod library;
pub mod media;
pub mod musicbrainz;
pub mod pipeline;
pub mod repeats;
pub mod review;
pub mod split;
pub mod tools;
