//! Runs slang filter chains on Vulkan.
//!
//! A frame goes through three stages:
//!
//! 1. **input** crops, flips and downsamples the captured image to the
//!    resolution the shader should treat as "the console's output";
//! 2. **chain** runs the preset's passes;
//! 3. **composite** centres the result in the window-sized output image, which
//!    can be exported as a dmabuf for the toolkit to show without a copy.

mod chain;
mod context;
mod geometry;
mod measure;
mod output;
mod present;
mod renderer;
mod resource;
mod source;
mod stages;
mod uniforms;

pub use chain::{FilterChain, HdrUse, Moment, PartUse, PreparedPreset, missing_textures};
pub use context::{Context, ContextOptions, GpuInfo};
pub use geometry::{Aspect, Crop, DisplayOptions, Geometry, Rect, Size, Zoom};
pub use measure::{Changes, Lattice, Side, Steps, Tracker};
pub use output::{DmabufPlane, ExportedImage, FormatModifier, OutputFrame};
pub use present::{Presenter, Window};
pub use renderer::{MOST_WAITING, Pixels, Rendered, Renderer, Target};
pub use source::{DmabufFrame, DmabufInputPlane, PixelFormat, PixelFrame, SourceFrame};
