//! uddhar: rescue photos and videos from failing SD cards and USB drives.
//!
//! [`rescue`] copies everything readable into an image, good areas first, and records what
//! failed in a ddrescue-compatible [`mapfile`]. [`carve`] then finds photos and videos in the
//! image by their structure, without needing the card's file system.

pub mod device;
pub mod mapfile;
pub mod rescue;
pub mod sim;

pub mod carve;
