//! uddhar: rescue photos and videos from failing SD cards and USB drives.
//!
//! [`rescue`] copies everything readable into an image, good areas first, and records what
//! failed in a ddrescue-compatible [`mapfile`]. [`carve`] finds photos and videos in the image
//! by their structure, without needing the card's file system, and [`recover`] saves them.

pub mod carve;
pub mod device;
pub mod mapfile;
pub mod recover;
pub mod rescue;
pub mod session;
pub mod sim;
#[cfg(windows)]
pub mod windows;
