//! `albedo doctor`: what the build already knows about an app.
//!
//! Every check is a derivation, not a list somebody keeps by hand, so it cannot
//! drift from the app it describes.

pub mod matrix;

pub use matrix::{Finding, Matrix, ReachKey, Read, ReadSubject, RouteReach};
