//! Discovery: what a tree says about itself, before anything is started.
//!
//! The first of the four layers in `docs/discovery.md` —
//! evidence, catalogue, selection, acquisition. Everything here is a pure
//! function over the filesystem returning a value with its reasons; no
//! process is spawned and no lock is taken.

pub mod catalogue;
pub mod evidence;
pub mod roots;
pub mod selection;
pub mod skip;
