//! Snapshots in an object store.
//!
//! [`pack`] turns a snapshot into two objects: the data, with what a starting VM uses first in
//! front, and a manifest that says which bytes of it are which pages. [`Fetch`] gives a VM its
//! snapshot from their URLs while the VM runs (DESIGN.md, "Snapshots in an object store").

mod buffer;
mod fetch;
mod http;
mod manifest;
mod pack;

#[cfg(test)]
pub(crate) use fetch::archive_of_pack;
pub use fetch::Fetch;
pub use pack::{pack, Pack, Packed};
