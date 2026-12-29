//! A preset's passes and the images that flow between them.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;
use glaze_shader::{
    CompiledPass, CompiledPreset, Lut, MemberType, Parameter, UniformBlock, WrapMode,
};
use image::RgbaImage;
use rayon::prelude::*;

use crate::context::Context;
use crate::geometry::{Rect, Size};
use crate::output::HDR_FORMAT;
use crate::resource::{Buffer, Commands, FIRST_LEVEL, Image, Sampler, extent, mip_levels};
use crate::stages::{PipelineInfo, QUAD_STRIDE, begin_rendering, create_pipeline};
use crate::uniforms::{TextureRef, Uniform, Value, write};

pub(crate) const ORIGINAL_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// The slang quad: a unit square whose texture coordinates equal its position.
#[rustfmt::skip]
const QUAD: [f32; 24] = [
    0.0, 0.0, 0.0, 1.0,  0.0, 0.0,
    1.0, 0.0, 0.0, 1.0,  1.0, 0.0,
    0.0, 1.0, 0.0, 1.0,  0.0, 1.0,
    1.0, 1.0, 0.0, 1.0,  1.0, 1.0,
];

/// Maps the unit square onto Vulkan clip space.
#[rustfmt::skip]
const MVP: [f32; 16] = [
     2.0,  0.0, 0.0, 0.0,
     0.0,  2.0, 0.0, 0.0,
     0.0,  0.0, 1.0, 0.0,
    -1.0, -1.0, 0.0, 1.0,
];

const BOTH_STAGES: vk::ShaderStageFlags = vk::ShaderStageFlags::from_raw(
    vk::ShaderStageFlags::VERTEX.as_raw() | vk::ShaderStageFlags::FRAGMENT.as_raw(),
);

/// Which frame a picture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    /// Counts the frames of the source, or would, if it had 60 per second.
    pub frame: u32,
    /// Faster screens can show each frame in several parts, for example to
    /// follow the beam of a CRT down the screen. The first part is 1.
    pub part: u32,
    pub parts: u32,
}

impl Moment {
    pub const fn whole(frame: u32) -> Self {
        Self {
            frame,
            part: 1,
            parts: 1,
        }
    }
}

/// What a shader does with the parts of a [`Moment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartUse {
    #[default]
    Ignores,
    /// It can work with them, but was made for whole frames as well.
    Reads,
    /// It does nothing without them.
    Needs,
}

/// What a picture is for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Light {
    /// An HDR screen, which can show more than white.
    pub hdr: bool,
    /// How bright white is, in candela per square metre.
    pub white: f32,
}

/// What the numbers in a picture stand for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// Shares of white, as screens always got them.
    Srgb,
    /// Absolute brightness and more colours, known as HDR10.
    Pq,
}

/// How a shader makes pictures for HDR screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrUse {
    #[default]
    Never,
    /// Whenever this parameter is on.
    Switched(usize),
    /// When it is told that the screen can show them.
    Told,
    Always,
}

/// Parameters of the libretro collection that turn it on and off.
const HDR_SWITCHES: [&str; 2] = ["hcrt_hdr", "EnableHDR"];

/// A preset with everything read from disk, ready to be put on a GPU.
#[derive(Clone)]
pub struct PreparedPreset {
    pub preset: CompiledPreset,
    luts: Vec<RgbaImage>,
    missing: Vec<String>,
}

/// The textures that a preset's shaders want, but that it does not declare.
pub fn missing_textures(preset: &CompiledPreset) -> Vec<String> {
    let mut missing = Vec::new();
    for (index, pass) in preset.passes.iter().enumerate() {
        for texture in &pass.reflection.textures {
            let known = TextureRef::from_name(&texture.name, index, preset).is_some();
            if !known && !missing.contains(&texture.name) {
                missing.push(texture.name.clone());
            }
        }
    }
    missing
}

impl PreparedPreset {
    pub fn load(path: &Path) -> Result<Self> {
        let mut preset = glaze_shader::compile_preset(path)?;
        let mut luts = preset
            .luts
            .par_iter()
            .map(|lut| {
                let image = image::open(&lut.path).with_context(|| {
                    format!("could not load the texture {}", lut.path.display())
                })?;
                Ok(image.into_rgba8())
            })
            .collect::<Result<Vec<_>>>()?;
        // An empty texture in their place usually costs only a detail, such as
        // a label, where giving up would cost the whole picture.
        let missing = missing_textures(&preset);
        for name in &missing {
            tracing::warn!("{}: nothing provides the texture `{name}`", path.display());
            luts.push(RgbaImage::new(1, 1));
            preset.luts.push(Lut {
                name: name.clone(),
                path: Default::default(),
                linear: false,
                mipmap: false,
                wrap: WrapMode::default(),
            });
        }
        Ok(Self {
            preset,
            luts,
            missing,
        })
    }

    /// Shows the input as it is.
    pub fn none() -> Self {
        Self {
            preset: CompiledPreset {
                name: String::new(),
                path: Default::default(),
                passes: Vec::new(),
                luts: Vec::new(),
                parameters: Vec::new(),
            },
            luts: Vec::new(),
            missing: Vec::new(),
        }
    }
}

struct Member {
    in_push: bool,
    offset: u32,
    ty: MemberType,
    uniform: Uniform,
}

struct Binding {
    slot: u32,
    texture: TextureRef,
    sampler: usize,
}

struct Pass {
    set_layout: vk::DescriptorSetLayout,
    set: vk::DescriptorSet,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    uniform_slot: u32,
    uniforms: Option<Buffer>,
    push: Vec<u8>,
    members: Vec<Member>,
    bindings: Vec<Binding>,
    scale: Option<glaze_shader::Scale>,
    format: vk::Format,
    frame_count_mod: u32,
    context: Arc<Context>,
}

impl Drop for Pass {
    fn drop(&mut self) {
        // SAFETY: chains are only dropped between frames. The descriptor set
        // goes away with its pool.
        unsafe {
            let device = &self.context.device;
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// What a pass draws to. `feedback` holds the previous frame, and the two swap
/// places every frame.
#[derive(Default)]
struct PassImages {
    output: Option<Image>,
    feedback: Option<Image>,
    keep_feedback: bool,
    mipmapped: bool,
}

struct DescriptorPool {
    raw: vk::DescriptorPool,
    context: Arc<Context>,
}

impl Drop for DescriptorPool {
    fn drop(&mut self) {
        // SAFETY: chains are only dropped between frames.
        unsafe { self.context.device.destroy_descriptor_pool(self.raw, None) };
    }
}

pub struct FilterChain {
    name: String,
    missing: Vec<String>,
    passes: Vec<Pass>,
    images: Vec<PassImages>,
    luts: Vec<Image>,
    /// Newest first; the front is the current input.
    history: VecDeque<Image>,
    history_length: usize,
    history_mipmapped: bool,
    samplers: Vec<Sampler>,
    quad: Buffer,
    parameters: Vec<Parameter>,
    values: Vec<f32>,
    viewport: Size,
    animated: bool,
    part_use: PartUse,
    hdr_use: HdrUse,
    _descriptors: Option<DescriptorPool>,
    context: Arc<Context>,
}

impl FilterChain {
    /// Creates the pipelines and uploads the textures. This can take a while
    /// for large presets, but may run on any thread.
    pub fn build(context: &Arc<Context>, prepared: &PreparedPreset) -> Result<Self> {
        let preset = &prepared.preset;
        let formats = pass_formats(preset);
        let samplers = sampler_table(context)?;

        let passes = (0..preset.passes.len())
            .into_par_iter()
            .map(|index| {
                Pass::new(context, preset, index, &formats).with_context(|| {
                    let path = &preset.passes[index].config.path;
                    format!("pass {index} ({})", path.display())
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let mut chain = Self {
            name: preset.name.clone(),
            missing: prepared.missing.clone(),
            images: passes.iter().map(|_| PassImages::default()).collect(),
            passes,
            luts: upload_luts(context, &preset.luts, &prepared.luts)?,
            history: VecDeque::new(),
            history_length: 1,
            history_mipmapped: false,
            samplers,
            quad: Buffer::new(
                context,
                size_of_val(&QUAD),
                vk::BufferUsageFlags::VERTEX_BUFFER,
            )?,
            values: preset.parameters.iter().map(|p| p.default).collect(),
            parameters: preset.parameters.clone(),
            viewport: Size::default(),
            animated: false,
            part_use: part_use(preset),
            hdr_use: hdr_use(preset),
            _descriptors: None,
            context: context.clone(),
        };
        chain.quad.bytes_mut()[..size_of_val(&QUAD)].copy_from_slice(bytemuck::cast_slice(&QUAD));
        chain.plan(preset);
        chain.allocate_sets()?;
        Ok(chain)
    }

    /// Notes which images have to outlive a frame or need smaller levels.
    fn plan(&mut self, preset: &CompiledPreset) {
        for (index, compiled) in preset.passes.iter().enumerate() {
            if compiled.config.mipmap_input {
                match index {
                    0 => self.history_mipmapped = true,
                    _ => self.images[index - 1].mipmapped = true,
                }
            }
            for binding in &self.passes[index].bindings {
                match binding.texture {
                    TextureRef::History(n) => {
                        self.history_length = self.history_length.max(n + 1);
                        self.animated |= n > 0;
                    }
                    TextureRef::Feedback(n) => {
                        self.images[n].keep_feedback = true;
                        self.animated = true;
                    }
                    _ => {}
                }
            }
            self.animated |= compiled
                .reflection
                .members()
                .any(|m| m.name == "FrameCount" && m.used);
        }
    }

    fn allocate_sets(&mut self) -> Result<()> {
        if self.passes.is_empty() {
            return Ok(());
        }
        let textures: usize = self.passes.iter().map(|p| p.bindings.len()).sum();
        let count = self.passes.len() as u32;
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::UNIFORM_BUFFER,
                descriptor_count: count,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: (textures as u32).max(1),
            },
        ];
        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(count)
            .pool_sizes(&sizes);
        // SAFETY: `info` is complete.
        let raw = unsafe { self.context.device.create_descriptor_pool(&info, None) }?;
        self._descriptors = Some(DescriptorPool {
            raw,
            context: self.context.clone(),
        });
        let layouts: Vec<_> = self.passes.iter().map(|p| p.set_layout).collect();
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(raw)
            .set_layouts(&layouts);
        // SAFETY: the pool was sized for exactly these sets.
        let sets = unsafe { self.context.device.allocate_descriptor_sets(&info) }?;
        for (pass, set) in self.passes.iter_mut().zip(sets) {
            pass.set = set;
        }
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Textures that the shaders want, but that nothing provides.
    pub fn missing_textures(&self) -> &[String] {
        &self.missing
    }

    pub fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }

    pub fn set_parameter(&mut self, name: &str, value: f32) {
        if let Some(index) = self.parameters.iter().position(|p| p.name == name) {
            self.values[index] = value;
        }
    }

    /// Whether the picture changes over time even if the input does not.
    pub fn is_animated(&self) -> bool {
        self.animated
    }

    pub fn part_use(&self) -> PartUse {
        self.part_use
    }

    /// Whether it has something to show on HDR screens, as it is set now.
    pub fn wants_hdr(&self) -> bool {
        self.encoding(true) == Encoding::Pq
    }

    /// What its pictures consist of.
    pub(crate) fn encoding(&self, hdr: bool) -> Encoding {
        let pq = match self.hdr_use {
            HdrUse::Never => false,
            HdrUse::Switched(index) => hdr && self.values[index] >= 1.0,
            HdrUse::Told => hdr,
            HdrUse::Always => true,
        };
        if pq { Encoding::Pq } else { Encoding::Srgb }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.passes.is_empty()
    }

    /// Creates whatever images do not match the new sizes yet.
    pub(crate) fn resize(&mut self, original: Size, viewport: Size) -> Result<()> {
        self.viewport = viewport;
        let mips = if self.history_mipmapped {
            mip_levels(original)
        } else {
            1
        };
        if self.history.front().is_none_or(|i| i.size != original) {
            self.history.clear();
            for _ in 0..self.history_length {
                self.history
                    .push_back(self.new_image(original, ORIGINAL_FORMAT, mips)?);
            }
        }

        let max = self.context.max_image_size();
        let last = self.passes.len().saturating_sub(1);
        let mut source = original;
        for index in 0..self.passes.len() {
            let pass = &self.passes[index];
            let size = match pass.scale {
                Some(scale) => Size::new(
                    scale
                        .x
                        .resolve(source.width, viewport.width, original.width),
                    scale
                        .y
                        .resolve(source.height, viewport.height, original.height),
                ),
                None if index == last => viewport,
                None => source,
            }
            .clamped(max);
            source = size;

            let images = &self.images[index];
            if images.output.as_ref().is_some_and(|i| i.size == size) {
                continue;
            }
            let mips = if images.mipmapped {
                mip_levels(size)
            } else {
                1
            };
            let format = pass.format;
            let output = self.new_image(size, format, mips)?;
            let feedback = images
                .keep_feedback
                .then(|| self.new_image(size, format, mips))
                .transpose()?;
            let images = &mut self.images[index];
            images.output = Some(output);
            images.feedback = feedback;
        }
        Ok(())
    }

    fn new_image(&self, size: Size, format: vk::Format, mips: u32) -> Result<Image> {
        let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST;
        Image::new(&self.context, size, format, mips, usage)
    }

    /// Moves history and feedback on, and returns the image the new input goes
    /// in. The parts of a frame share one input.
    pub(crate) fn advance(
        &mut self,
        commands: vk::CommandBuffer,
        moment: Moment,
    ) -> Result<&Image> {
        if moment.part <= 1 {
            self.history.rotate_right(1);
        }
        for images in &mut self.images {
            if images.keep_feedback {
                std::mem::swap(&mut images.output, &mut images.feedback);
            }
        }
        let persistent = self.history.iter().chain(
            self.images
                .iter()
                .flat_map(|i| [&i.output, &i.feedback])
                .flatten(),
        );
        for image in persistent.filter(|i| i.is_new()) {
            image.clear(commands);
        }
        self.history
            .front()
            .ok_or_else(|| anyhow!("the chain has no size yet"))
    }

    /// Runs every pass. The input must have been drawn already.
    pub(crate) fn run(
        &mut self,
        commands: vk::CommandBuffer,
        moment: Moment,
        light: Light,
    ) -> Result<()> {
        self.history
            .front()
            .ok_or_else(|| anyhow!("the chain has no size yet"))?
            .finish(commands);
        for index in 0..self.passes.len() {
            self.write_uniforms(index, moment, light)?;
            self.write_textures(index)?;
            self.draw(commands, index)?;
        }
        Ok(())
    }

    /// The finished picture.
    pub(crate) fn picture(&self) -> Result<&Image> {
        match self.passes.len() {
            0 => self.image(TextureRef::History(0), 0),
            n => self.image(TextureRef::Output(n - 1), n),
        }
    }

    fn image(&self, texture: TextureRef, pass: usize) -> Result<&Image> {
        match texture {
            TextureRef::Source if pass == 0 => self.history.front(),
            TextureRef::Source => self.images[pass - 1].output.as_ref(),
            TextureRef::History(n) => self.history.get(n),
            TextureRef::Output(n) => self.images[n].output.as_ref(),
            TextureRef::Feedback(n) => self.images[n].feedback.as_ref(),
            TextureRef::Lut(n) => self.luts.get(n),
        }
        .ok_or_else(|| anyhow!("{texture:?} is not available in pass {pass}"))
    }

    fn write_uniforms(&mut self, index: usize, moment: Moment, light: Light) -> Result<()> {
        let output = self.image(TextureRef::Output(index), index)?.size;
        let original = self.image(TextureRef::History(0), index)?.size;
        let values = self.passes[index]
            .members
            .iter()
            .map(|member| {
                Ok(match member.uniform {
                    Uniform::Mvp => Value::Mat4(MVP),
                    Uniform::OutputSize => output.into(),
                    Uniform::FinalViewportSize => self.viewport.into(),
                    // Images that nothing samples may not exist, but their
                    // sizes are still well defined.
                    Uniform::TextureSize(TextureRef::Feedback(n)) => {
                        self.image(TextureRef::Output(n), index)?.size.into()
                    }
                    Uniform::TextureSize(TextureRef::History(_)) => original.into(),
                    Uniform::TextureSize(texture) => self.image(texture, index)?.size.into(),
                    Uniform::FrameCount => {
                        let modulo = self.passes[index].frame_count_mod;
                        let frame = moment.frame;
                        Value::Int(frame.checked_rem(modulo).unwrap_or(frame) as i32)
                    }
                    Uniform::Part => Value::Int(moment.part as i32),
                    Uniform::Parts => Value::Int(moment.parts as i32),
                    Uniform::HdrMode => Value::Int(light.hdr.into()),
                    Uniform::BrightnessNits => Value::Float(light.white),
                    Uniform::Parameter(n) if self.hdr_use == HdrUse::Switched(n) && !light.hdr => {
                        Value::Float(0.0)
                    }
                    Uniform::Parameter(n) => Value::Float(self.values[n]),
                    Uniform::ConstantInt(v) => Value::Int(v),
                    Uniform::ConstantFloat(v) => Value::Float(v),
                    Uniform::OriginalAspect => {
                        Value::Float(original.width as f32 / original.height as f32)
                    }
                    Uniform::Unknown => Value::Float(0.0),
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let pass = &mut self.passes[index];
        for (member, value) in pass.members.iter().zip(values) {
            let block = if member.in_push {
                &mut pass.push[..]
            } else if let Some(buffer) = &mut pass.uniforms {
                buffer.bytes_mut()
            } else {
                continue;
            };
            write(block, member.offset, member.ty, value);
        }
        Ok(())
    }

    fn write_textures(&self, index: usize) -> Result<()> {
        let pass = &self.passes[index];
        let images = pass
            .bindings
            .iter()
            .map(|binding| {
                Ok(vk::DescriptorImageInfo {
                    sampler: self.samplers[binding.sampler].raw,
                    image_view: self.image(binding.texture, index)?.view,
                    image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut writes: Vec<_> = pass
            .bindings
            .iter()
            .zip(&images)
            .map(|(binding, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(pass.set)
                    .dst_binding(binding.slot)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(std::slice::from_ref(info))
            })
            .collect();
        let buffer = pass
            .uniforms
            .as_ref()
            .map(|buffer| vk::DescriptorBufferInfo {
                buffer: buffer.raw,
                offset: 0,
                range: vk::WHOLE_SIZE,
            });
        if let Some(info) = &buffer {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(pass.set)
                    .dst_binding(pass.uniform_slot)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(std::slice::from_ref(info)),
            );
        }
        // SAFETY: the set is idle, because the previous frame has finished.
        unsafe { self.context.device.update_descriptor_sets(&writes, &[]) };
        Ok(())
    }

    fn draw(&self, commands: vk::CommandBuffer, index: usize) -> Result<()> {
        let device = &self.context.device;
        let pass = &self.passes[index];
        let target = self.image(TextureRef::Output(index), index)?;
        target.discard(commands, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        let area = Rect {
            x: 0,
            y: 0,
            size: target.size,
        };
        // SAFETY: `commands` is recording; everything bound belongs to the
        // chain, which outlives the frame.
        unsafe {
            // Some shaders discard pixels, so start from a known colour.
            begin_rendering(&self.context, commands, target, area, true);
            device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pass.pipeline);
            device.cmd_bind_vertex_buffers(commands, 0, &[self.quad.raw], &[0]);
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                pass.layout,
                0,
                &[pass.set],
                &[],
            );
            if !pass.push.is_empty() {
                device.cmd_push_constants(commands, pass.layout, BOTH_STAGES, 0, &pass.push);
            }
            device.cmd_draw(commands, QUAD.len() as u32 * 4 / QUAD_STRIDE, 1, 0, 0);
            device.cmd_end_rendering(commands);
        }
        target.finish(commands);
        Ok(())
    }
}

fn part_use(preset: &CompiledPreset) -> PartUse {
    let reads = |pass: &CompiledPass| {
        let names = ["CurrentSubFrame", "TotalSubFrames"];
        let mut members = pass.reflection.members();
        members.any(|m| m.used && names.contains(&m.name.as_str()))
    };
    // Nothing in a shader tells whether it depends on them, but the libretro
    // collection keeps those that do in one place.
    let made_for_them = |pass: &CompiledPass| {
        pass.config
            .path
            .components()
            .any(|c| c.as_os_str() == "subframe-bfi")
    };
    let mut readers = preset.passes.iter().filter(|p| reads(p)).peekable();
    if readers.peek().is_none() {
        PartUse::Ignores
    } else if readers.any(made_for_them) {
        PartUse::Needs
    } else {
        PartUse::Reads
    }
}

fn hdr_use(preset: &CompiledPreset) -> HdrUse {
    let Some(last) = preset.passes.last() else {
        return HdrUse::Never;
    };
    if last
        .reflection
        .members()
        .any(|m| m.used && m.name == "HDRMode")
    {
        return HdrUse::Told;
    }
    if pass_format(last) != HDR_FORMAT {
        return HdrUse::Never;
    }
    let is_switch = |p: &Parameter| HDR_SWITCHES.contains(&p.name.as_str());
    match preset.parameters.iter().position(is_switch) {
        Some(index) => HdrUse::Switched(index),
        None => HdrUse::Always,
    }
}

impl Pass {
    fn new(
        context: &Arc<Context>,
        preset: &CompiledPreset,
        index: usize,
        formats: &[vk::Format],
    ) -> Result<Self> {
        let compiled = &preset.passes[index];
        let reflection = &compiled.reflection;

        let mut bindings = Vec::new();
        for texture in &reflection.textures {
            let reference = TextureRef::from_name(&texture.name, index, preset)
                .ok_or_else(|| anyhow!("the shader wants an unknown texture `{}`", texture.name))?;
            bindings.push(Binding {
                slot: texture.binding,
                texture: reference,
                sampler: sampler_for(reference, index, preset, formats),
            });
        }

        let mut members = Vec::new();
        let blocks = [
            (false, &reflection.uniforms),
            (true, &reflection.push_constants),
        ];
        for (in_push, block) in blocks {
            for member in block.iter().flat_map(|b| &b.members) {
                let uniform = Uniform::from_name(&member.name, index, preset);
                if uniform == Uniform::Unknown && member.used {
                    tracing::warn!(
                        "{}: nothing provides the uniform `{}`",
                        compiled.config.path.display(),
                        member.name
                    );
                }
                members.push(Member {
                    in_push,
                    offset: member.offset,
                    ty: member.ty,
                    uniform,
                });
            }
        }

        let push_size = block_size(&reflection.push_constants);
        let limit = context.limits.max_push_constants_size;
        if push_size > limit {
            bail!(
                "the shader needs {push_size} bytes of push constants, but this GPU allows {limit}"
            );
        }
        let uniforms = match block_size(&reflection.uniforms) {
            0 => None,
            size => Some(Buffer::new(
                context,
                size as usize,
                vk::BufferUsageFlags::UNIFORM_BUFFER,
            )?),
        };

        let mut pass = Self {
            set_layout: vk::DescriptorSetLayout::null(),
            set: vk::DescriptorSet::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            uniform_slot: reflection.uniforms.as_ref().map_or(0, |b| b.binding),
            uniforms,
            push: vec![0; push_size as usize],
            members,
            bindings,
            scale: compiled.config.scale,
            format: formats[index],
            frame_count_mod: compiled.config.frame_count_mod,
            context: context.clone(),
        };
        pass.create_layouts()?;
        pass.pipeline = create_pipeline(
            context,
            &PipelineInfo {
                vertex: &compiled.vertex,
                fragment: &compiled.fragment,
                layout: pass.layout,
                format: pass.format,
                quad: true,
            },
        )?;
        Ok(pass)
    }

    fn create_layouts(&mut self) -> Result<()> {
        let slot = |binding, ty| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(BOTH_STAGES)
        };
        let mut slots: Vec<_> = self
            .bindings
            .iter()
            .map(|b| slot(b.slot, vk::DescriptorType::COMBINED_IMAGE_SAMPLER))
            .collect();
        if self.uniforms.is_some() {
            slots.push(slot(self.uniform_slot, vk::DescriptorType::UNIFORM_BUFFER));
        }
        let mut seen = HashSet::new();
        if let Some(repeated) = slots.iter().find(|s| !seen.insert(s.binding)) {
            bail!("binding {} is used for two things", repeated.binding);
        }

        let ranges = [vk::PushConstantRange {
            stage_flags: BOTH_STAGES,
            offset: 0,
            size: self.push.len() as u32,
        }];
        let device = &self.context.device;
        // SAFETY: standard creation; `self` cleans up on failure.
        unsafe {
            self.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&slots),
                None,
            )?;
            let layouts = [self.set_layout];
            let mut info = vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts);
            if !self.push.is_empty() {
                info = info.push_constant_ranges(&ranges);
            }
            self.layout = device.create_pipeline_layout(&info, None)?;
        }
        Ok(())
    }
}

fn block_size(block: &Option<UniformBlock>) -> u32 {
    block.as_ref().map_or(0, |b| b.size.next_multiple_of(4))
}

fn pass_formats(preset: &CompiledPreset) -> Vec<vk::Format> {
    let last = preset.passes.len().saturating_sub(1);
    preset
        .passes
        .iter()
        .enumerate()
        .map(|(index, pass)| {
            let format = pass_format(pass);
            // The last pass writes display values. Encoding them as sRGB would
            // apply gamma a second time, as the specification points out.
            let is_final = index == last && pass.config.scale.is_none();
            if is_final && hdr_use(preset) != HdrUse::Never {
                return HDR_FORMAT;
            }
            if is_final || (index == last && format == vk::Format::R8G8B8A8_SRGB) {
                vk::Format::R8G8B8A8_UNORM
            } else {
                format
            }
        })
        .collect()
}

fn pass_format(pass: &CompiledPass) -> vk::Format {
    if let Some(name) = &pass.format {
        if let Some(format) = parse_format(name) {
            return format;
        }
        tracing::warn!("{}: unknown format {name}", pass.config.path.display());
    }
    if pass.config.float_framebuffer {
        vk::Format::R16G16B16A16_SFLOAT
    } else if pass.config.srgb_framebuffer {
        vk::Format::R8G8B8A8_SRGB
    } else {
        vk::Format::R8G8B8A8_UNORM
    }
}

fn parse_format(name: &str) -> Option<vk::Format> {
    use vk::Format as F;
    Some(match name {
        "R8_UNORM" => F::R8_UNORM,
        "R8_UINT" => F::R8_UINT,
        "R8_SINT" => F::R8_SINT,
        "R8G8_UNORM" => F::R8G8_UNORM,
        "R8G8_UINT" => F::R8G8_UINT,
        "R8G8_SINT" => F::R8G8_SINT,
        "R8G8B8A8_UNORM" => F::R8G8B8A8_UNORM,
        "R8G8B8A8_UINT" => F::R8G8B8A8_UINT,
        "R8G8B8A8_SINT" => F::R8G8B8A8_SINT,
        "R8G8B8A8_SRGB" => F::R8G8B8A8_SRGB,
        "A2B10G10R10_UNORM_PACK32" => F::A2B10G10R10_UNORM_PACK32,
        "A2B10G10R10_UINT_PACK32" => F::A2B10G10R10_UINT_PACK32,
        "R16_UINT" => F::R16_UINT,
        "R16_SINT" => F::R16_SINT,
        "R16_SFLOAT" => F::R16_SFLOAT,
        "R16G16_UINT" => F::R16G16_UINT,
        "R16G16_SINT" => F::R16G16_SINT,
        "R16G16_SFLOAT" => F::R16G16_SFLOAT,
        "R16G16B16A16_UINT" => F::R16G16B16A16_UINT,
        "R16G16B16A16_SINT" => F::R16G16B16A16_SINT,
        "R16G16B16A16_SFLOAT" => F::R16G16B16A16_SFLOAT,
        "R32_UINT" => F::R32_UINT,
        "R32_SINT" => F::R32_SINT,
        "R32_SFLOAT" => F::R32_SFLOAT,
        "R32G32_UINT" => F::R32G32_UINT,
        "R32G32_SINT" => F::R32G32_SINT,
        "R32G32_SFLOAT" => F::R32G32_SFLOAT,
        "R32G32B32A32_UINT" => F::R32G32B32A32_UINT,
        "R32G32B32A32_SINT" => F::R32G32B32A32_SINT,
        "R32G32B32A32_SFLOAT" => F::R32G32B32A32_SFLOAT,
        _ => return None,
    })
}

const WRAPS: [(WrapMode, vk::SamplerAddressMode); 4] = [
    (
        WrapMode::ClampToBorder,
        vk::SamplerAddressMode::CLAMP_TO_BORDER,
    ),
    (WrapMode::ClampToEdge, vk::SamplerAddressMode::CLAMP_TO_EDGE),
    (WrapMode::Repeat, vk::SamplerAddressMode::REPEAT),
    (
        WrapMode::MirroredRepeat,
        vk::SamplerAddressMode::MIRRORED_REPEAT,
    ),
];

/// Every combination, in the order `sampler_index` expects.
fn sampler_table(context: &Arc<Context>) -> Result<Vec<Sampler>> {
    let mut samplers = Vec::with_capacity(WRAPS.len() * 4);
    for (_, address) in WRAPS {
        for linear in [false, true] {
            for mipmap in [false, true] {
                samplers.push(Sampler::new(context, linear, mipmap, address)?);
            }
        }
    }
    Ok(samplers)
}

fn sampler_index(wrap: WrapMode, linear: bool, mipmap: bool) -> usize {
    let wrap = WRAPS.iter().position(|(w, _)| *w == wrap).unwrap_or(0);
    wrap * 4 + usize::from(linear) * 2 + usize::from(mipmap)
}

/// Filtering is configured per pass for its *source*, so any other texture uses
/// the settings of the pass it is the source of.
fn sampler_for(
    texture: TextureRef,
    pass: usize,
    preset: &CompiledPreset,
    formats: &[vk::Format],
) -> usize {
    let (owner, format) = match texture {
        TextureRef::Lut(n) => {
            let Lut {
                wrap,
                linear,
                mipmap,
                ..
            } = preset.luts[n];
            return sampler_index(wrap, linear, mipmap);
        }
        TextureRef::Source => (
            pass,
            pass.checked_sub(1).map_or(ORIGINAL_FORMAT, |p| formats[p]),
        ),
        TextureRef::History(_) => (0, ORIGINAL_FORMAT),
        TextureRef::Output(n) => (n + 1, formats[n]),
        TextureRef::Feedback(n) => (n, formats[n]),
    };
    let config = &preset.passes[owner.min(preset.passes.len() - 1)].config;
    let linear = config.filter_linear && !is_integer(format);
    sampler_index(config.wrap, linear, config.mipmap_input)
}

/// Integer images cannot be filtered.
fn is_integer(format: vk::Format) -> bool {
    let name = format!("{format:?}");
    name.contains("UINT") || name.contains("SINT")
}

fn upload_luts(context: &Arc<Context>, luts: &[Lut], pictures: &[RgbaImage]) -> Result<Vec<Image>> {
    if luts.is_empty() {
        return Ok(Vec::new());
    }
    let max = context.max_image_size();
    let mut uploads = Vec::with_capacity(luts.len());
    for (lut, picture) in luts.iter().zip(pictures) {
        let size = Size::new(picture.width(), picture.height());
        if size.is_empty() || size != size.clamped(max) {
            bail!("the texture {} has an unusable size", lut.path.display());
        }
        let mut staging = Buffer::new(
            context,
            picture.as_raw().len(),
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        staging.bytes_mut()[..picture.as_raw().len()].copy_from_slice(picture.as_raw());
        let image = Image::new(
            context,
            size,
            vk::Format::R8G8B8A8_UNORM,
            if lut.mipmap { mip_levels(size) } else { 1 },
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        uploads.push((staging, image));
    }
    Commands::new(context)?.run(|commands| {
        for (staging, image) in &uploads {
            image.discard(commands, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            let region = vk::BufferImageCopy::default()
                .image_subresource(FIRST_LEVEL)
                .image_extent(extent(image.size));
            // SAFETY: the buffer holds exactly one tightly packed image.
            unsafe {
                context.device.cmd_copy_buffer_to_image(
                    commands,
                    staging.raw,
                    image.raw,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }
            image.finish(commands);
        }
        Ok(())
    })?;
    Ok(uploads.into_iter().map(|(_, image)| image).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_indices_match_the_table_order() {
        let mut expected = 0;
        for (wrap, _) in WRAPS {
            for linear in [false, true] {
                for mipmap in [false, true] {
                    assert_eq!(sampler_index(wrap, linear, mipmap), expected);
                    expected += 1;
                }
            }
        }
    }

    #[test]
    fn integer_formats_are_recognised() {
        assert!(is_integer(vk::Format::R32G32B32A32_UINT));
        assert!(is_integer(vk::Format::R8_SINT));
        assert!(!is_integer(vk::Format::R16G16B16A16_SFLOAT));
        assert!(!is_integer(vk::Format::R8G8B8A8_SRGB));
    }
}
