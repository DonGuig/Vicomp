//! GPU compositing for Vicomp (wgpu).
//!
//! Uploads decoded [`Frame`](vicomp_decode::Frame)s as YUV plane textures, converts
//! them to RGB in a fragment shader, and composites the sources per the active view
//! mode via an egui paint callback.

mod compositor;

pub use compositor::{fit_quad_scale, CompositorResources, LoupeView, VideoCallback};
